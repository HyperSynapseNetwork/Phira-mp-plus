# 参与 Phira-mp+ 贡献

感谢你愿意帮助 Phira-mp+（PMP）。本文只说明反馈问题、提出功能和提交代码的入口与最低要求；文档总索引与按角色阅读路径见 [`docs/README.md`](docs/README.md)，部署、接口和插件细节从那里进入。

## 反馈 Bug

- 先搜索现有 [Issues](https://github.com/HyperSynapseNetwork/Phira-mp-plus/issues) 与文档，确认问题没有被报告或已有说明。
- 使用 [Bug 反馈](https://github.com/HyperSynapseNetwork/Phira-mp-plus/issues/new?template=bug.yml) 模板，至少填写版本（`pmpd --version` 或 `GET /api/version`）、部署方式、复现步骤、期望结果与实际结果。
- 附日志或配置时，先删除数据库密码、`auth_token`、玩家 IP 等敏感信息。
- 安全漏洞不要公开提交，请按 [SECURITY.md](SECURITY.md) 的流程联系。

## 提出功能请求

- 使用 [功能请求](https://github.com/HyperSynapseNetwork/Phira-mp-plus/issues/new?template=feature.yml) 模板，说明使用场景、建议行为和已考虑过的替代方案。
- 先确认现有配置、插件或[功能总览](docs/features.md)没有覆盖该需求；适合插件实现的能力可以先看[插件开发指南](docs/plugin-dev.md)。

## 贡献代码

1. 从最新 `main` 切分支，一个 PR 只做一件事；不要混入无关格式化或重构。
2. 修改行为时补测试，并同步受影响的文档（README、`docs/`、`CHANGELOG.md`）；文档归属、自动校验与写作/迁移约定见 [文档贡献指南](docs/development/docs-contributing.md)。
3. 本地至少运行：

   ```bash
   cargo fmt --all -- --check
   cargo check --locked --workspace --all-targets --all-features
   cargo test --locked --workspace --all-features
   cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
   ```

   改动版本轴时另跑 `python3 scripts/check-versioning.py --check`。完整测试说明见[测试指南](docs/development/testing.md)。CI 会执行同一组门禁，以 CI 结果为准。
4. PR 中说明变更内容、测试证据和影响范围；涉及 wire 协议、WIT/ABI、公共 API、配置或数据库迁移的破坏性变更必须单独列出。
5. 不要提交密钥、token、`.env` 或未脱敏日志。

仓库根的 [AGENTS.md](AGENTS.md) 提供项目结构、可核实命令和关键不变量；使用 AI 辅助开发时可以把它作为参考，它不是强制规则。文档的组织方式与自动校验约定见 [`docs/README.md`](docs/README.md) 的“文档维护约定”与[文档贡献指南](docs/development/docs-contributing.md)。

## 分支与发布

- `main` 是唯一开发分支；功能、修复和文档都从 `main` 切分支，通过 PR 合回 `main`。
- 发布由维护者通过 `Bump Version` 工作流完成：在 `main` 上提交版本号、创建 `v<version>` tag 并触发 Release。日常 PR 不自行打 tag。
- 版本轴与发布规则见[六轴版本](docs/versioning.md)。

## 范围与支持

- 一个 PR 尽量小且可审查；与主题无关的改动请拆成独立 PR。
- 项目不承诺支持窗口、响应时限或某个功能一定被接受；维护者会按可用时间处理 issue 和 PR。
