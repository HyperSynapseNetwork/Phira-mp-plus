#!/usr/bin/env bash
set -euo pipefail

# docgen.sh -- WIT -> Markdown API documentation generator
#
# Parses wit/phira-plugin.wit, looks up each method's required capability from
# the drift-checked table in docs/api.md (single source:
# phira-mp-plus-server/src/capabilities/mod.rs), and generates:
#   docs/api/plugin-api.md            -- Interface/method reference
#   docs/api/capability-table.md      -- Capability -> covered methods table
#
# Run from the repo root:
#   bash scripts/docgen.sh

# ---------------------------------------------------------------------------
# Locate repo root
# ---------------------------------------------------------------------------
if GIT_ROOT=$(git rev-parse --show-toplevel 2>/dev/null); then
  cd "$GIT_ROOT"
else
  cd "$(dirname "${BASH_SOURCE[0]}")/.."
fi

WIT="wit/phira-plugin.wit"
OUT_DIR="docs/api"
OUT_API="${OUT_DIR}/plugin-api.md"
OUT_CAP="${OUT_DIR}/capability-table.md"

if [ ! -f "$WIT" ]; then
  echo "ERROR: $WIT not found." >&2
  exit 1
fi

mkdir -p "$OUT_DIR"

# Write JSON summary to a temp file to avoid bash variable expansion issues
TMP_JSON=$(mktemp)
trap 'rm -f "$TMP_JSON"' EXIT

python3 - "$WIT" > "$TMP_JSON" << 'PYEOF'
import json, re, sys

wit_path = sys.argv[1]
with open(wit_path) as wf:
    wit = wf.read()
interfaces = []
in_iface = False
brace_depth = 0
iface_name = ""
iface_doc = ""
iface_body = ""
doc_buf = ""

for line in wit.split("\n"):
    stripped = line.strip()

    if not in_iface and stripped.startswith("///"):
        doc_buf += stripped.lstrip("/").strip() + " "
        continue

    m = re.match(r'\s*interface\s+([a-zA-Z0-9_-]+)\s*\{', line)
    if m and not in_iface:
        iface_name = m.group(1)
        iface_doc = doc_buf.strip()
        doc_buf = ""
        in_iface = True
        brace_depth = 1
        iface_body = ""
        continue

    if in_iface:
        iface_body += line + "\n"
        brace_depth += line.count("{") - line.count("}")
        if brace_depth <= 0:
            interfaces.append({
                "interface": iface_name,
                "doc": iface_doc,
                "body": iface_body
            })
            in_iface = False
            iface_name = ""
            iface_doc = ""
            iface_body = ""

    if not in_iface and not stripped.startswith("///") and stripped:
        doc_buf = ""

def extract_methods(body):
    methods = []
    for line in body.split("\n"):
        ls = line.strip()
        if not ls or ls.startswith("use ") or ls.startswith("record ") or ls.startswith("variant ") or ls == "}":
            continue
        rm = re.match(r'\s*([a-zA-Z0-9_-]+)\s*:\s*func\s*\(([^)]*)\)\s*(->\s*(.*))?', line)
        if rm:
            mname = rm.group(1)
            params = rm.group(2).strip()
            ret = (rm.group(4) or "").strip().rstrip(";").strip()
            methods.append({"name": mname, "params": params, "return": ret})
    return methods

for iface in interfaces:
    iface["methods"] = extract_methods(iface["body"])

exports = []
in_world = False
brace_depth = 0
for line in wit.split("\n"):
    if re.match(r'\s*world\s+phira-plugin-v3', line):
        in_world = True
        brace_depth = 1
        continue
    if not in_world:
        continue
    brace_depth += line.count("{") - line.count("}")
    if brace_depth <= 0:
        break
    rm = re.match(r'\s*export\s+([a-zA-Z0-9_-]+)\s*:\s*func\s*\(([^)]*)\)\s*(->\s*(.*))?', line)
    if rm:
        mname = rm.group(1)
        params = rm.group(2).strip()
        ret = (rm.group(4) or "").strip().rstrip(";").strip()
        exports.append({"name": mname, "params": params, "return": ret})

print(json.dumps({"interfaces": interfaces, "exports": exports}))
PYEOF

# ---------------------------------------------------------------------------
# Run Python generator script, passing the JSON file path and output paths
# ---------------------------------------------------------------------------
export TMP_JSON OUT_API OUT_CAP
python3 << 'PYEOF'
import json, os, re

# Read the JSON summary
json_path = os.environ['TMP_JSON']
with open(json_path) as f:
    data = json.load(f)

out_api = os.environ['OUT_API']
out_cap = os.environ['OUT_CAP']

# ------- Capability mapping (derived from docs/api.md) -------
# Capability declarations live in exactly one place:
# phira-mp-plus-server/src/capabilities/mod.rs. docs/api.md §三 publishes the
# capability -> WIT method table and scripts/check-docs.py verifies it against
# the catalog, so this script reads that table instead of keeping a second
# hard-coded mapping next to the catalog.
api_doc_path = os.path.join(os.path.dirname(os.path.dirname(out_api)), "api.md")
with open(api_doc_path, encoding="utf-8") as f:
    api_doc = f.read()
mapping_section = api_doc.split("## 三、Capability 映射表", 1)[1].split("\n---", 1)[0]
all_caps = []
default_caps = set()
method_caps = {}
for line in mapping_section.splitlines():
    m = re.match(r"\|\s*`([a-z0-9.\-]+)`\s*\|\s*(.*?)\s*\|\s*(✅|❌)", line)
    if not m:
        continue
    cap = m.group(1)
    all_caps.append(cap)
    if m.group(3) == "✅":
        default_caps.add(cap)
    for iface, meth in re.findall(r"([a-z][a-z0-9-]*)\.`([a-z0-9-]+)`", m.group(2)):
        method_caps[(iface, meth)] = cap

def get_method_cap(iface, mname):
    return method_caps.get((iface, mname), "none")

IFACE_DESC = {
    "phira-types": "核心数据类型",
    "phira-host": "核心主机 API",
    "phira-events": "事件类型定义",
    "phira-query": "用户/房间数据查询",
    "phira-room-mgmt": "房间管理操作",
    "phira-user-mgmt": "用户管理与封禁",
    "phira-messaging": "消息发送与广播",
    "phira-persistence": "持久化数据查询",
    "phira-admin": "管理员 ID 配置",
    "phira-config": "插件配置管理",
    "phira-crypto": "密码学操作",
    "phira-timer": "非实时定时器",
    "phira-tcp": "TCP 网络连接",
    "phira-room-state": "结构化房间状态查询",
    "phira-handler": "自定义 API handler 注册与管理",
    "phira-runtime": "运行时诊断",
}

# ============== plugin-api.md ==============
with open(out_api, "w") as f:
    f.write("# Phira-mp+ 插件 API 参考\n\n")
    f.write("> 自动生成自 `wit/phira-plugin.wit`。请勿手动编辑。\n")
    f.write("> 重新生成: `bash scripts/docgen.sh`\n\n")
    f.write("## 接口概览\n\n")
    f.write("| 接口 | 方法数 | 描述 |\n|---|---|---|\n")

    for iface in data["interfaces"]:
        name = iface["interface"]
        mcount = len(iface["methods"])
        desc = IFACE_DESC.get(name, "")
        f.write(f"| {name} | {mcount} | {desc} |\n")

    export_count = len(data["exports"])
    f.write(f"| exports（插件导出） | {export_count} | 插件生命周期与事件回调 |\n")
    f.write("\n")

    # Interface detail sections
    for iface in data["interfaces"]:
        name = iface["interface"]
        doc = iface["doc"]
        methods = iface["methods"]
        body = iface["body"]

        f.write(f"## {name}\n\n")
        if doc:
            f.write(f"{doc}\n\n")

        if not methods:
            f.write("本接口仅定义类型，不包含可调用方法。\n\n")
            for line in body.split("\n"):
                m = re.match(r'\s*record\s+([a-zA-Z0-9_-]+)\s*\{', line)
                if m:
                    f.write(f"### record `{m.group(1)}`\n\n")
            for line in body.split("\n"):
                m = re.match(r'\s*variant\s+([a-zA-Z0-9_-]+)\s*\{', line)
                if m:
                    f.write(f"### variant `{m.group(1)}`\n\n")
            f.write("---\n")
            continue

        for m in methods:
            mname = m["name"]
            params = m["params"]
            ret = m["return"] or "（无）"
            cap_val = get_method_cap(name, mname)
            cap_str = f"`{cap_val}`" if cap_val != "none" else "（无 — 公开 API）"

            f.write(f"### `{mname}`\n\n")
            body_lines = body.split("\n")
            for i, bl in enumerate(body_lines):
                if f"{mname}:" in bl and "func" in bl:
                    if i > 0 and body_lines[i-1].strip().startswith("///"):
                        f.write(f"{body_lines[i-1].strip().lstrip('/').strip()}\n\n")
                    break

            f.write("**参数**:  \n")
            if params:
                # Parse params respecting angle brackets (don't split on commas inside <>)
                param_list = []
                depth = 0
                current = ""
                for ch in params:
                    if ch == '<':
                        depth += 1
                        current += ch
                    elif ch == '>':
                        depth -= 1
                        current += ch
                    elif ch == ',' and depth == 0:
                        param_list.append(current.strip())
                        current = ""
                    else:
                        current += ch
                if current.strip():
                    param_list.append(current.strip())

                for p in param_list:
                    if ":" in p:
                        pname, ptype = p.split(":", 1)
                        f.write(f"- `{pname.strip()}`: `{ptype.strip()}`\n")
                    else:
                        f.write(f"- `{p}`\n")
            else:
                f.write("（无）\n")
            f.write("\n")

            f.write(f"**返回值**: `{ret}`\n\n")
            f.write(f"**所需 Capability**: {cap_str}\n\n")

        f.write("---\n")

    # Exports section
    f.write("\n## exports（插件导出）\n\n")
    f.write("插件必须实现的导出函数（由主机调用）。\n\n")
    for m in data["exports"]:
        mname = m["name"]
        params = m["params"]
        ret = m["return"] or "（无）"
        f.write(f"### `{mname}`\n\n")
        f.write("**参数**:  \n")
        if params:
            param_list = []
            depth = 0
            current = ""
            for ch in params:
                if ch == '<':
                    depth += 1; current += ch
                elif ch == '>':
                    depth -= 1; current += ch
                elif ch == ',' and depth == 0:
                    param_list.append(current.strip()); current = ""
                else:
                    current += ch
            if current.strip():
                param_list.append(current.strip())

            for p in param_list:
                if ":" in p:
                    pname, ptype = p.split(":", 1)
                    f.write(f"- `{pname.strip()}`: `{ptype.strip()}`\n")
                else:
                    f.write(f"- `{p}`\n")
        else:
            f.write("（无）\n")
        f.write("\n")
        f.write(f"**返回值**: `{ret}`\n\n")
        f.write("**所需 Capability**: （无 — 插件自身实现）\n\n")

print(f"Generated: {out_api}")

# ============== capability-table.md ==============
cap_to_methods = {c: [] for c in all_caps}

for iface in data["interfaces"]:
    name = iface["interface"]
    for m in iface["methods"]:
        cap_val = get_method_cap(name, m["name"])
        if cap_val != "none" and cap_val in cap_to_methods:
            cap_to_methods[cap_val].append(f"{name}.`{m['name']}`")

for m in data["exports"]:
    cap_val = get_method_cap("exports", m["name"])
    if cap_val != "none" and cap_val in cap_to_methods:
        cap_to_methods[cap_val].append(f"exports.`{m['name']}`")

with open(out_cap, "w") as f:
    f.write("# Capability 映射表\n\n")
    f.write("> 自动生成。每项 Capability 对应一组 WIT 方法，主机根据插件的 manifest 授予。\n\n")
    f.write("| Capability | 覆盖方法 | 默认可用 |\n|---|---|---|\n")
    for c in all_caps:
        methods_str = ", ".join(cap_to_methods[c]) if cap_to_methods[c] else "（无）"
        default_str = "✅" if c in default_caps else "❌ 需 manifest"
        f.write(f"| `{c}` | {methods_str} | {default_str} |\n")
    f.write("\n")

print(f"Generated: {out_cap}")
PYEOF

# ---------------------------------------------------------------------------
# Summary
# ---------------------------------------------------------------------------
echo ""
echo "========================================"
echo " 文档生成完成！"
echo "========================================"
echo "  API 参考:      $OUT_API"
echo "  Capability 表: $OUT_CAP"
echo ""
echo " 若 WIT 文件或能力映射发生变更，请重新运行:"
echo "   bash scripts/docgen.sh"
