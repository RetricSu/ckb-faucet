# CKB Testnet Faucet

CKB Pudge 测试网水龙头，支持原生 CKB 和 cWBTC。一个 Rust/Axum 服务同时提供领取页面、静态资源和申请 API，使用 SQLite 保存申请队列及发放状态。服务结构见[架构说明](docs/architecture.md)。

![Pudge 测试网水龙头领取页，包含顶栏网络状态、CKB 与 cWBTC 资产切换、地址实时校验、竖向进度时间线、额度规则与常见问题](docs/images/faucet-pudge-real.png)

截图展示 Pudge 测试网双资产领取页与已确认申请的进度时间线。

## 1. 从 GHCR 部署和运维

Compose 默认使用 `ghcr.io/ckb-devrel/ckb-faucet:v0.1.10`（运维镜像默认 `ghcr.io/ckb-devrel/ckb-faucet-ops:v0.1.10`）。部署机需要 Docker Engine / Docker Desktop、Compose v2、Pudge RPC / 索引器，以及对应资产的热钱包。`ckb-devrel` 下的公开镜像支持匿名拉取；生产部署建议用发布记录中的 digest 固定镜像版本。具体权限和 digest 获取流程见 [GHCR 发布与接入指南](docs/pudge-release-ghcr.md)。

从 `v0.1.10` 起，官方发布镜像位于 `ghcr.io/ckb-devrel/`。已有部署若在 `.env` 中显式设置了 `FAUCET_IMAGE` 或 `FAUCET_OPS_IMAGE`，仍以 `.env` 为准。

使用 Kubernetes 部署时，参照 [Kubernetes 接入指南](docs/kubernetes-deployment.md) 配置镜像、钱包挂载和 SQLite 持久卷。

在仓库根目录执行以下命令。已有 `faucet/.env` 时直接沿用并检查其中的配置。

```sh
cd faucet
cp -n .env.example .env
# 先编辑 .env，填写 FAUCET_CKB_SECRET_FILE 和 FAUCET_CWBTC_SECRET_FILE。
# 两项均为宿主机 0600 JSON 密钥文件的绝对路径。
docker compose pull && docker compose up -d --no-build
```

启动后访问 [领取页面](http://127.0.0.1:3000/)，并用下面的命令检查进程、运行模式和资产。若改了 `FAUCET_PORT`，相应替换端口。

```sh
curl -fsS http://127.0.0.1:3000/healthz
curl -fsS http://127.0.0.1:3000/api/config
docker compose logs --tail=50 faucet
```

- `.env.example` 默认双资产并启用真实发放。仅 CKB 时设置 `COMPOSE_FILE=compose.yaml` 并保持 `FAUCET_REAL_CWBTC` 未设置或为 `false`，只填写 CKB 密钥路径。只接单时设置 `FAUCET_NO_SENDER=true`。
- 拆分 UTXO、回收测试币和跟踪交易请使用独立的 [faucet-ops 运维镜像](docs/faucet-ops-cli.md)。
- 密钥格式、容器用户权限、持久卷、停发与故障处理见 [GHCR 运维手册](faucet/README.md)。发版、升级与回滚见 [GHCR 发布与接入指南](docs/pudge-release-ghcr.md)，库存盘点和人工补仓见[值班 Runbook](docs/dual-asset-replenishment-runbook.md)。

## 2. 本地开发（原生启动）

安装 Rust stable（含 Cargo）和本机 C 构建工具链（macOS 可用 Xcode Command Line Tools；Debian / Ubuntu 需要 `gcc`、`make`、`perl`、`pkg-config` 和 `libssl-dev`）。首次构建需要下载 Cargo 依赖。准备两个独立的 Pudge 钱包 JSON，权限为 `0600`，格式见 [GHCR 运维手册](faucet/README.md)。默认使用 `https://testnet.ckb.dev` RPC 与 `https://testnet.ckb.dev/indexer` 索引器。

在仓库根目录的新终端运行。先将示例里的两个钱包路径换成实际路径。下面的命令使用正式构建，连接真实 Pudge 测试网并启用双资产接单。

```sh
faucet_dev_dir="$(mktemp -d)"
cargo run --locked --manifest-path faucet/Cargo.toml --bin faucet -- \
  --no-sender --real-cwbtc --db "$faucet_dev_dir/pudge.db" --addr 127.0.0.1:3000 \
  --pudge-secrets /secure/path/ckb-hot.json \
  --pudge-cwbtc-secrets /secure/path/cwbtc-hot.json
```

等终端输出 `faucet intake listening` 后，打开 [http://127.0.0.1:3000/](http://127.0.0.1:3000/)。启动时会先检查节点并读取 Pudge 创世区块，公网 RPC 较慢时页面要稍后才可访问。另开终端检查模式：

```sh
curl -fsS http://127.0.0.1:3000/api/config
```

双资产实模式应返回 `mode=pudge-real`、`network=ckb_testnet` 和 `assets=["ckb","cwbtc"]`，页面顶栏显示「Pudge Testnet」。

- **看到「本地模拟」或 `mode=mock`**。检查访问的端口是否还在指向旧进程，例如用 `lsof -nP -iTCP:3000 -sTCP:LISTEN` 查看。停掉旧的模拟进程，再用上面的完整 `cargo run` 命令和单独的 SQLite 路径启动。显式启用 `--features local-mock` 会使默认模式变为模拟。
- **看到「Pudge Testnet」，但申请一直排队**。上面的 `--no-sender` 只接单。联调链上发放时，先确认钱包有对应资产和足够的 CKB 容量与手续费，再去掉 `--no-sender`，并检查终端没有设置 `FAUCET_NO_SENDER=true`。
- **钱包地址与私钥不匹配**。若钱包由仓库根目录的 `keygen` 工具生成，它打印的地址编码可能与 faucet 要求的格式不同。把钱包 JSON 的 `address` 设为 `""`，由 faucet 从私钥派生。
- **节点被拒绝**。自定义端点可传 `--pudge-rpc` 与 `--pudge-indexer`。RPC 必须是 Pudge 测试网，`ckb_dev` 会被拒绝。

仅 CKB 时去掉 `--real-cwbtc` 和 `--pudge-cwbtc-secrets`，并保持 `FAUCET_REAL_CWBTC` 未设置或为 `false`。要保留本地申请记录，重启时复用原来实模式的 `--db` 路径。

前端文件位于 [`faucet/static/`](faucet/static/)，由同一个服务提供，无需启动独立的前端进程。修改后重启 `cargo run` 重新编译，再强制刷新浏览器。按 Ctrl+C 可停止服务。模拟启动、Rust 测试和浏览器回归见[开发与测试指南](docs/development-and-testing.md)。
