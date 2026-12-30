# Kubernetes 部署 Pudge 水龙头

将下列配置加入运维侧的 Deployment 和 Service。镜像、钱包文件格式和应用参数与 [Compose 部署](../faucet/README.md) 相同。

## 镜像和 Pod

- 用发布记录中的 digest 固定 `containers[].image`。当前服务镜像已发布为 `ghcr.io/ckb-devrel/ckb-faucet:v0.1.10`（digest `sha256:441fa0a10d2dcf4f9fa1aa87f2a595486538dd3e1de6186f629459b62ef64ba9`），公开包支持节点匿名拉取；运维 Job 镜像对应 `ghcr.io/ckb-devrel/ckb-faucet-ops:v0.1.10`（digest `sha256:0945d4b50fb11d69374dbfcfaec041004117ed63d39214cb292cffdf5c0ba83f`）。当前发布镜像为 `linux/amd64`，混合架构集群可用 `nodeSelector` 选择 `kubernetes.io/arch: amd64`。若改用私有镜像，再通过同命名空间的 `imagePullSecrets` 授权。[Kubernetes Secret 文档](https://kubernetes.io/docs/concepts/configuration/secret/#container-image-pull-secrets)
- Deployment 使用 `replicas: 1` 和 `strategy.type: Recreate`，给 Pod 保留 30 秒终止宽限期。升级时由 Deployment 先停止旧 Pod，再创建新 Pod。手动删除或替换 Pod 前也要确认旧发送器已退出。切换自 Compose 时，先停止原服务并备份 SQLite，再让新 Pod 接管钱包和数据库。[Deployment 更新策略](https://kubernetes.io/docs/concepts/workloads/controllers/deployment/#recreate-deployment)
- 容器按 UID/GID `10001:10001` 运行。将支持 SQLite WAL 文件锁的块存储 PVC 挂到 `/var/lib/faucet`，确认 UID 10001 可写入该目录，持久化数据库和 WAL 相关文件。沿用同一个 PVC 升级，避免多个节点共享同一 SQLite 网络文件系统。[SQLite 与 WAL](https://sqlite.org/wal.html)
- Service 指向容器的 TCP 3000，使用 HTTP `/healthz` 作为 startup 和 readiness probe。接入集群 Ingress 后按实际代理链配置 `FAUCET_TRUSTED_PROXY_HOPS`，并限制可直接访问 Pod 的来源。

## 应用参数和钱包

| 环境变量 | Pod 内配置 |
| --- | --- |
| `FAUCET_ADDR` | `0.0.0.0:3000` |
| `FAUCET_DB` | `/var/lib/faucet/pudge-dual.db` |
| `FAUCET_PUDGE_SECRETS` | `/run/secrets/ckb-hot.json` |
| `FAUCET_REAL_CWBTC` | 双资产时设为 `true` |
| `FAUCET_PUDGE_CWBTC_SECRETS` | 双资产时设为 `/run/secrets/cwbtc-hot.json`，使用独立钱包 |
| `FAUCET_PUDGE_RPC` / `FAUCET_PUDGE_INDEXER` | 按集群出网配置填写 Pudge RPC 和索引器 |
| `FAUCET_NO_SENDER` | 首次接入可设为 `true`，检查健康和资产配置后再按运维安排开启发放 |

用集群现有的 Secret 管理流程提供钱包 JSON，确保最终挂到应用的文件属于 UID 10001，权限为 `0600`，并将挂载设为只读。若 Secret 投影无法直接满足文件权限，可让同一 UID 的 init container 读取组可读的投影文件，以 `umask 077` 复制到内存型 `emptyDir`，应用只读挂载副本。检查副本的 UID 和权限。更新钱包 Secret 后重建 Pod，让 init container 重新复制，再核对启动日志。[Kubernetes 卷文档](https://kubernetes.io/docs/concepts/storage/volumes/#secret)

## 运维任务

按需用独立的 `ckb-faucet-ops` 镜像 digest 启动 Job，沿用镜像的入口点，通过 Job 的 `args` 传入 [CLI 参数](faucet-ops-cli.md)。只挂载所需钱包文件，证据写入运维侧持久卷的 `/evidence`。外部补仓 `replenish` 只需要外部出资钱包与目标地址；需要读台账的操作按 [维护窗口流程](dual-asset-replenishment-runbook.md) 使用数据库，只读挂载时确认 PVC 允许同节点访问。会签名广播的 Job 使用 `restartPolicy: Never` 和 `backoffLimit: 0`，失败后先核对链上状态再决定是否重跑。
