use fluent::concurrent::FluentBundle;
use fluent::{FluentArgs, FluentResource};
use once_cell::sync::Lazy;
use std::sync::Arc;
use tokio::task_local;
use tracing::error;
use unic_langid::LanguageIdentifier;

pub static LOCALE: Lazy<LanguageIdentifier> = Lazy::new(|| "en-US".parse().unwrap());

#[derive(Debug, Clone)]
pub struct Language(pub LanguageIdentifier);

impl Default for Language {
    fn default() -> Self {
        Self(LOCALE.clone())
    }
}

impl std::str::FromStr for Language {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        let s = s.replace('_', "-");
        let id: LanguageIdentifier = s.parse().map_err(|_| ())?;
        Ok(Self(id))
    }
}

type Bundle = FluentBundle<FluentResource>;

fn make_bundle(source: &str, locale: &'static str) -> Bundle {
    // Never panic on a malformed translation file: a broken locale should
    // degrade to missing keys (which fall back to the key name), not take the
    // whole process (and every test that touches l10n) down with it.
    let res = match FluentResource::try_new(source.to_owned()) {
        Ok(res) => res,
        Err((res, errors)) => {
            error!(locale, errors = ?errors, "locale resource has parse errors");
            res
        }
    };
    let langid: LanguageIdentifier = locale.parse().expect("valid langid");
    let mut bundle = FluentBundle::new_concurrent(vec![langid]);
    if let Err(errors) = bundle.add_resource(res) {
        error!(locale, errors = ?errors, "failed to add locale resource");
    }
    // Fluent 默认在 placeable 前后插入双向隔离字符（\u{2068}/\u{2069}），
    // 部分客户端会渲染成方块，统一关闭。
    bundle.set_use_isolating(false);
    bundle
}

// Concurrent FluentBundle is Send+Sync, so we can use Lazy directly
pub static EN_BUNDLE: Lazy<Bundle> =
    Lazy::new(|| make_bundle(include_str!("../locales/en-US.ftl"), "en-US"));
pub static ZH_CN_BUNDLE: Lazy<Bundle> =
    Lazy::new(|| make_bundle(include_str!("../locales/zh-CN.ftl"), "zh-CN"));
pub static ZH_TW_BUNDLE: Lazy<Bundle> =
    Lazy::new(|| make_bundle(include_str!("../locales/zh-TW.ftl"), "zh-TW"));

/// Pick the bundle for a language tag.
///
/// `zh`, `zh-Hans`, `zh-SG` and any other Simplified variant use the zh-CN
/// bundle; `zh-Hant`, `zh-HK`, `zh-MO` and `zh-TW` use zh-TW. Before this,
/// only the exact tags `zh-CN`/`zh-TW` matched and every other Chinese tag
/// silently fell back to English.
fn bundle_for(lang: &LanguageIdentifier) -> &'static Bundle {
    let tag = lang.to_string().to_ascii_lowercase();
    if tag == "zh" || tag.starts_with("zh-") {
        if tag.contains("tw") || tag.contains("hk") || tag.contains("mo") || tag.contains("hant") {
            &ZH_TW_BUNDLE
        } else {
            &ZH_CN_BUNDLE
        }
    } else {
        &EN_BUNDLE
    }
}

task_local! {
    pub static LANGUAGE: Arc<Language>;
}

/// Safely get the current language, falling back to a default if not in a scope.
pub fn current_language() -> Arc<Language> {
    LANGUAGE
        .try_with(|v| Arc::clone(v))
        .unwrap_or_else(|_| Arc::new(Language::default()))
}

#[macro_export]
macro_rules! tl {
    ($id:expr) => {{
        let lang = $crate::l10n::current_language();
        let id: &str = $id;
        $crate::l10n::try_translate(&lang.0, id)
    }};
    ($id:expr, $($key:ident => $value:expr),* $(,)?) => {{
        let lang = $crate::l10n::current_language();
        let id: &str = $id;
        let mut args = fluent::FluentArgs::new();
        $(
            args.set(stringify!($key), $value);
        )*
        $crate::l10n::try_translate_with_args(&lang.0, id, &args)
    }};
}

pub fn try_translate(lang: &LanguageIdentifier, id: &str) -> String {
    translate_bundle(bundle_for(lang), id)
}

pub fn try_translate_with_args(lang: &LanguageIdentifier, id: &str, args: &FluentArgs) -> String {
    translate_bundle_with_args(bundle_for(lang), id, args)
}

/// Convenience: translate for a `Language` with dynamic args.
/// Use this in send_system() helpers instead of the tl! macro (which requires a task-local scope).
pub fn translate_system(lang: &Language, key: &str, args: &FluentArgs) -> String {
    try_translate_with_args(&lang.0, key, args)
}

fn translate_bundle(bundle: &Bundle, id: &str) -> String {
    let Some(msg) = bundle.get_message(id) else {
        error!("failed to get message {id:?}");
        return id.to_owned();
    };
    let Some(value) = msg.value() else {
        error!("failed to get value of {id:?}");
        return id.to_owned();
    };
    let mut errors = vec![];
    let translated = bundle.format_pattern(value, None, &mut errors);
    if !errors.is_empty() {
        error!("failed to format message {id:?}: {errors:?}");
    }
    translated.into_owned()
}

fn translate_bundle_with_args(bundle: &Bundle, id: &str, args: &FluentArgs) -> String {
    let Some(msg) = bundle.get_message(id) else {
        error!("failed to get message {id:?}");
        return id.to_owned();
    };
    let Some(value) = msg.value() else {
        error!("failed to get value of {id:?}");
        return id.to_owned();
    };
    let mut errors = vec![];
    let translated = bundle.format_pattern(value, Some(args), &mut errors);
    if !errors.is_empty() {
        error!("failed to format message {id:?}: {errors:?}");
    }
    translated.into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lang(tag: &str) -> LanguageIdentifier {
        tag.parse().expect("valid test langid")
    }

    #[test]
    fn chinese_variants_do_not_fall_back_to_english() {
        assert_eq!(
            try_translate(&lang("zh-Hans"), "room-not-found"),
            "房间不存在"
        );
        assert_eq!(try_translate(&lang("zh"), "room-not-found"), "房间不存在");
        assert_eq!(
            try_translate(&lang("zh-SG"), "room-not-found"),
            "房间不存在"
        );
    }

    #[test]
    fn traditional_variants_use_the_traditional_bundle() {
        for tag in ["zh-TW", "zh-HK", "zh-MO", "zh-Hant"] {
            assert_eq!(
                try_translate(&lang(tag), "room-not-found"),
                "房間不存在",
                "{tag} must load the traditional bundle"
            );
        }
    }

    #[test]
    fn other_languages_use_english() {
        assert_eq!(
            try_translate(&lang("en-US"), "room-not-found"),
            "Room not found"
        );
        assert_eq!(
            try_translate(&lang("fr-FR"), "room-not-found"),
            "Room not found"
        );
    }
}
