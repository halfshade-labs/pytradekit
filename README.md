# CCTradeKit

CCTradeKit（Crypto Currency Trading Toolkit，原 PyTradeKit）提供加密货币交易所连接、行情数据、类型、校验和基础设施工具。业务决策和私有配置由调用方管理。

## Python

在独立虚拟环境中从选定的 Git 版本安装。Python 包不依赖 Rust 编译器。

```sh
git clone --branch compat/python-b2221c39 https://github.com/halfshade-labs/cctradekit.git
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

## 兼容版本

此分支保留历史 Python 接口，仅用于需要固定版本的调用方。请检出所需的完整提交后安装。当前项目和 Rust 文档见 [主分支](https://github.com/halfshade-labs/cctradekit/tree/main)。
