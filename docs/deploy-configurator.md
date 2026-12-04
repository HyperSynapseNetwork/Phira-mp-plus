# 部署配置器（已并入 install.sh）

原先只生成 `server_config.yml` 的配置器已升级为完整的生命周期安装器：

- 文档：[\`docs/installer.md\`](installer.md)
- 入口：仓库根目录 \`install.sh\`（POSIX sh）

支持 `install` / `upgrade` / `rollback` / `uninstall` / `doctor` / `version`，
安全下载验签、systemd 单元、健康门禁、JSON/无人值守，以及 `--print-config`
纯预览模式。
