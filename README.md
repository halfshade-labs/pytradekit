# CCTradeKit

CCTradeKit（Crypto Currency Trading Toolkit，原 PyTradeKit）提供加密货币交易所连接、行情数据、类型、校验和基础设施工具。业务决策和私有配置由调用方管理。

## Python

在独立虚拟环境中从选定的 Git 版本安装。Python 包不依赖 Rust 编译器。

```sh
git clone https://github.com/halfshade-labs/cctradekit.git
cd cctradekit
python -m venv .venv
. .venv/bin/activate
python -m pip install .
```

新代码使用 `cctradekit`，过渡期内同一安装包继续提供 `pytradekit`。旧路径仍是实现所在目录，两种导入共享模块、类型、异常和运行时状态。

```python
from cctradekit.utils.custom_types import InstCode
from pytradekit.utils.custom_types import InstCode as LegacyInstCode

assert InstCode is LegacyInstCode
```

- 已固定到历史提交的项目可以继续使用原有依赖。迁移到新版时，同时更新分发名、仓库地址、完整 Git 提交和锁文件。
- 如果需要复用原有环境，请先卸载旧的 `pytradekit` 分发包，再安装 `cctradekit`，避免两个分发包覆盖相同的文件。
- 读取安装元数据时使用 `importlib.metadata.distribution("cctradekit")`。导入兼容性不改变旧提交的分发名。
- 不要把账户凭证、个人配置或真实账户数据提交到仓库。

## Rust

使用 Rust 1.90 或更高版本。新入口 `rust/cctradekit` 直接导出两个已有 crate 的类型。已有路径依赖 `rust/public-market` 和 `rust/wallet-snapshot` 继续受支持。

```toml
# Cargo.toml，假设两个仓库位于同一父目录
[dependencies]
cctradekit = { path = "../cctradekit/rust/cctradekit" }
```

```rust
use cctradekit::{public_market::Clock, wallet_snapshot::Venue};
```

可用 `default-features = false` 并在 `features` 中单独启用 `public-market` 或 `wallet-snapshot`。不需要安装 Python。

组合入口沿用行情模块的 JSON 数值范围。请用十进制字符串传递金额、价格和数量，避免 JSON 浮点转换损失精度。Cargo 会合并依赖特性，请勿在同一依赖图中额外启用 `serde_json/arbitrary_precision`。需要该特性处理原始 JSON 数字时，请在独立构建中直接使用原有的 `ptk-wallet-snapshot`。

```sh
cargo test --locked --manifest-path rust/cctradekit/Cargo.toml
cargo test --locked --manifest-path rust/public-market/Cargo.toml
cargo test --locked --manifest-path rust/wallet-snapshot/Cargo.toml
```

## ✨ 主要特性

- **多交易所支持**: 支持 20+ 主流数字货币交易所的 RESTful API 和 WebSocket 连接
- **统一接口**: 提供标准化的交易接口，简化多交易所集成
- **实时数据流**: 基于 WebSocket 的实时行情、订单和账户更新
- **配置管理**: 灵活的分层配置系统，支持环境变量、配置文件等多种方式
- **日志系统**: 集成 Slack/Lark 通知的结构化日志系统
- **数据库支持**: MongoDB 和 Redis 操作封装
- **时间处理**: 完善的时区、时间戳转换工具
- **异常处理**: 统一的异常体系和重试机制
- **测试覆盖**: 完整的单元测试和集成测试

## 🏦 支持的交易所

### RESTful API 支持

- **Binance** (币安) - 现货、合约、期权
- **OKX** (欧易)
- **Bybit**
- **KuCoin**
- **Huobi** (火币)
- **Gate.io**
- **Bitfinex**
- **Bitget**
- **Bitmart**
- **Bullish**
- **Coinw**
- **Exmo**
- **HashKey**
- **Kraken**
- **LBank**
- **Mercado**
- **MEXC**
- **Poloniex**
- **WazirX**
- **WOOX**

### WebSocket 支持

- Binance
- OKX
- Bybit
- KuCoin
- Huobi
- Bitfinex

## 🧪 测试

邮件通知的发送地址通过 `SendMail(..., from_email=...)` 或环境变量
`SMTP_FROM_EMAIL` 配置；库不再内置账户邮箱。未使用邮件模块的服务不受影响。

项目使用 pytest 进行测试，运行测试：

```bash
# 运行所有测试
pytest

# 运行特定测试文件
pytest tests/test_time_handler.py

# 运行测试并生成覆盖率报告
pytest --cov=pytradekit --cov-report=html

# 运行测试并显示详细输出
pytest -v
```

默认测试配置位于根目录的 `pytest.ini`。先安装 `requirements.txt`；
异步测试依赖 `pytest-asyncio`，缺少插件时 pytest 会直接失败，未执行的异步测试也会报错。

GitHub Actions 在 PR 创建/更新和 push 到 `main` 时运行测试；普通分支没有 PR 时，
push 不会触发该 workflow。

本地提交检查可通过 `python scripts/commit_tests.py install --repo . --project cctradekit` 安装，需要 Python 3.11 和 Docker。原有 `--project pytradekit` 配置仍然有效。

## 📝 代码规范

项目遵循严格的代码规范，详见 [CODING_STANDARDS.md](CODING_STANDARDS.md)。主要原则：

- 遵循 PEP 8 规范
- 遵循 SOLID、DRY、KISS、YAGNI 原则
- 函数名使用动词开头，snake_case 格式
- 类名使用 PascalCase 格式
- 所有测试使用 pytest
- 函数长度不超过 50 行
- 完整的类型注解和文档字符串

## 🔧 开发指南

### 添加新交易所支持

1. 在 `pytradekit/restful/` 创建新的客户端类
2. 实现标准的交易接口方法
3. 在 `pytradekit/ws/` 添加 WebSocket 支持（如需要）
4. 添加相应的单元测试

## 🤝 贡献指南

欢迎贡献代码！请遵循以下步骤：

1. Fork 本仓库
2. 创建特性分支 (`git checkout -b feature/AmazingFeature`)
3. 提交更改 (`git commit -m 'Add some AmazingFeature'`)
4. 推送到分支 (`git push origin feature/AmazingFeature`)
5. 开启 Pull Request

请确保：
- 代码符合项目规范
- 添加适当的测试
- 更新相关文档
- 通过所有测试

## 📄 许可证

本项目采用 MIT 许可证 - 查看 [LICENSE](LICENSE) 文件了解详情。

## 📞 联系方式

- 项目主页: https://github.com/halfshade-labs/cctradekit
- 问题反馈: https://github.com/halfshade-labs/cctradekit/issues

## 🙏 致谢

感谢所有为这个项目做出贡献的开发者！

---

**⚠️ 风险提示**: 数字货币交易存在高风险，使用本工具进行交易时请务必做好风险管理。本工具仅供学习和研究使用，使用者需自行承担交易风险。


### WebSocket transport diagnostics

OKX 私有 session 的状态提交和 orders 订阅均绑定触发回调的 socket。已开始的旧
login、orders ACK、close/error 回调在连接替换或 STOP 后不会改变当前 readiness；
订阅等待发送锁后再次检查身份，并向原 socket 发送，状态锁不覆盖网络 I/O。
新 socket 尚未执行 open 时也不会继承旧 session 的 logged-on/subscribed 状态。
health 如在两次取样间遇到 generation 替换，会保守返回未 ready，下一次读取再反映新 session。
同一 socket 已请求恢复或已断开时，晚到的 session ACK 也不能与旧 transport 快照拼成 ready。
合法流程仍为当前连接的 login 成功后订阅 orders/SPOT，再收到 ACK 才 ready。

`get_connection_health()["transport"]` 返回当前 connection generation 的有界诊断快照。
BN 使用已有 `stream_id`，并区分 spot/perp 与 public bookticker/private user data；
OKX 区分 public/private（当前 private orders 为 SPOT）。替换 socket 时重置诊断，旧 socket
的 callback 不更新当前快照。health 的 generation 和 transport 在同一短临界区内复制。
每次 callback 开始时，event/start 一起更新，finished/duration 清空，避免混入上次完成值。

`phase` 为 `connecting`、`open` 或 `closed`；`error_phase` 保留错误发生时的阶段
（callback 自身抛异常时为 `callback`）。`error_errno` 只读取数值 errno，最多沿 cause/context
检查 8 层；未知值为 null。协议 ping/pong callback 和 OKX application ping/pong 分开记录，
未观察到的时间为 null，不推断对端收包、网络故障根因或未收到的 pong。
`application_ping_attempt_ms` 是本次调用 send 前的时间，同时清空该次的
`application_ping_sent_ms`；只有 send 正常返回才记录 sent 时间。失败只保留 attempt，
成功发送也不证明对端已收到。快速 pong 仍可在 send 返回前被观察并清除 pending 状态。
OKX heartbeat 在发送锁内核对原 socket；等待发送时若该 socket 已被替换，本轮跳过，
下轮由新连接重新发起 ping，避免新 socket 收到没有对应 pending/诊断的旧连接 ping。
callback 起止为 UTC 毫秒，耗时使用 monotonic clock；100 ms 以上或异常的 callback 才额外
写 debug。生命周期/错误日志只使用固定字段，不记录 URL、payload、account ID、credential、
exception text 或远端 close reason。`local_close_reason` 仅为固定本地枚举。快照不保留历史
message；诊断快照本身不改变重连、backoff、订阅或 OKX application heartbeat 的间隔。

每个 generation 只输出一次 `terminal` debug 摘要。run exit、detached socket 的本地
close error，以及退休前已开始的 callback 完成日志持有当时的安全 context 和诊断引用，
因此替换 socket 后仍可记录原 generation 的 timing/error；这些引用不覆盖新 generation，
也不构成无界历史存储。退休之后才开始的 callback 仍被抑制。

连接等待保留 `connect_wait_result` 固定结果：`connected`、`deadline_elapsed`、
`recovery_requested`、`socket_thread_exit`、`stopped`、`socket_replaced`；
`connect_wait_ms` 为 monotonic 毫秒耗时。只有实际等待 deadline 到期才使用本地关闭标签
`handshake_timeout`；`connecting` 阶段仍不能单独区分 DNS、TCP、TLS 或 HTTP Upgrade。
socket detach 在同一临界区消费旧代次的恢复请求，避免 backoff 中的重复 close/run-exit
请求取消下一代连接；detach 后的新恢复或 URL rotation 请求继续保留，STOP 不再开启连接。
pending 请求只保留固定枚举 reason，并在 detach 消费；清理旧 socket 的 close/join 期间
收到的新请求不修改旧 generation 的诊断。若它取消下一代，`connect_failed` 保留其 reason。
STOP 早于 wait 完成时，已保留的 generation 仍补记 `connect_failed` 的 `stopped` 结果，
不会再次输出该 generation 的 `terminal`。
`terminal` 是当时的终态快照，不等待已开始的 callback 或所有并发 close I/O 完成。
晚到的 callback 完成或 close error 使用独立事件保留原 generation；排查时应按
`stream_id`/`generation` 关联这些事件，而不能只读 terminal 推断完整收尾顺序。

数据源时间与 transport 接收时间使用不同契约：BN `get_public_feed_health()` 优先取
整数 `E`，缺失（含 null）时取 `T`；只有 spot 同时缺少二者时才以本地接收时间观察新鲜度。
首条有效 quote 的源时间延迟包含 0 和 1000 ms 边界，后续 freshness 同时检查本地接收
时间和源时间。未来时间、错误类型或错误单位不能因为 callback 刚完成就被认作 fresh。
freshness 在每次查询时按当前时钟重算；首条有效 quote 指标只在接收并接受报价时记录。
OKX ticker 保留原始字符串 `ts`；其 transport health 不判断报价源时间新鲜度，下游仍须
验证 `ts`。这些健康观察均不替代交易执行前的报价校验。

同步 `BinanceWsManager.start_bookticker_stream()` / `update_bookticker_stream()`
的 perpetual public bookTicker 使用专用
`wss://fstream.binance.com/public/ws`，启动和首次动态更新均在第一次握手前选择路径；
重连沿用该路径。spot（含自定义 URL）、private user data 与其他 stream 的路由保留原状。
这是对齐 Binance [公共行情端点规范](https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/websocket-market-streams/Connect)，
不构成旧 `/ws` 导致自然断连或新路径提高稳定性的证明。满 24 小时断开、心跳、订阅重放、
generation 隔离和下游报价新鲜度检查仍需独立保证；单连接没有备用行情接管能力。

本地并发与时间边界回归（Python 3.11，无交易所连接）：

```bash
python -m pytest -o addopts= tests/test_websocket_lifecycle.py tests/test_okex_ws_keepalive.py tests/test_okex_ws_session_generation.py tests/test_ws_source_timestamp_boundaries.py tests/test_binance_bookticker_routing.py -q
```

测试覆盖阻塞 close 时的 health 读取、close 与已开始 callback 的交错、terminal 去重、
晚到 close error 的身份和脱敏，以及 BN/OKX 源时间类型、单位和新鲜度边界。
这些回归不代表生产自然断线/恢复已验收；实际恢复仍需另行观察重连、订阅确认和有效报价。
