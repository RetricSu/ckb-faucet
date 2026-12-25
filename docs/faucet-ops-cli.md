# faucet-ops：热钱包运维 CLI（拆分 UTXO / 回收测试币）

`faucet-ops` 是随仓库构建的**第二个二进制**（`faucet/src/bin/faucet_ops.rs`），用于 Pudge 测试网水龙头热钱包的运维操作：预拆独立输入（`split`）与测试币回收（`sweep`）。服务本体（`faucet` 二进制）不含这些管理功能，镜像也不附带。

**默认 dry-run**：不加 `--send` 时只打印计划（输入、输出、预计手续费），不落盘、不广播。

## 在部署机执行

正式版本使用独立镜像 `ghcr.io/retricsu/ckb-faucet-ops`。更新部署目录的 Compose 文件并在已有 `.env` 中设置与服务同一版本的 `FAUCET_OPS_IMAGE`，生产环境固定到运维镜像自己的 digest。以下命令在 `faucet/` 目录执行。直接指定服务名会启用 `ops` profile，日常 `docker compose up -d` 不会启动维护容器。

```sh
docker compose --profile ops pull faucet-ops
docker compose run --rm faucet-ops cells --secrets /run/secrets/ckb-hot.json
# 双资产部署还可以盘点 cWBTC
docker compose run --rm faucet-ops cells --asset cwbtc --secrets /run/secrets/cwbtc-hot.json
```

Compose 复用服务的 RPC、indexer、密钥和只读数据卷，通过 `FAUCET_OPS_DB` 指定线上 SQLite。所有仍在 `input_occupancies` 中的输入都被排除，包括已拒绝但待人工核查的批次。数据库打不开时停止操作。镜像默认把证据和 `.pending/` 台账写入 `/evidence`。同一钱包必须使用同一份持久卷（默认 `pudge-faucet-ops-evidence`），不可在另一台主机用空卷重试。Linux 默认 UID 为 10001，密钥应归运行用户所有且权限为 0600。

### 热钱包维护窗口

1. 暂停新流量，等发送器处理完在途批次。记录原配置，再执行 `FAUCET_NO_SENDER=true docker compose up -d --no-deps faucet`。停发后不会继续自动核对在途批次。
2. 复核批次。双资产示例如下，单资产改用 `--asset ckb` 并移除 `--cwbtc-secrets`。仅对已授权的非回环节点使用 `--allow-non-loopback`。如果仍有在途批次，停止维护并恢复发送器处理。

```sh
docker compose run --rm --entrypoint sh faucet-ops -ec '
  inventory_snapshot --db "$FAUCET_OPS_DB" --asset all \
    --secrets /run/secrets/ckb-hot.json --cwbtc-secrets /run/secrets/cwbtc-hot.json \
    --rpc "$FAUCET_PUDGE_RPC" --indexer "$FAUCET_PUDGE_INDEXER" --allow-non-loopback'
```

3. 将下文命令开头的 `faucet-ops` 换成 `docker compose run --rm faucet-ops`，密钥路径使用 `/run/secrets/`。回收时另用 `run --rm -v "$PWD/test-recipient.json:/keys/test-recipient.json:ro" faucet-ops ...` 挂载测试钱包。先预演，核对输入、收款地址及费用，再加 `--send --sender-paused-ack`。重播同样需要确认。CLI 台账只约束共享该目录的 CLI 进程，无法锁住服务发送器。
4. 通过 `status --tag TAG --wait 600` 跟踪。仅 `Committed` 自动清除对应占用。超时或拒绝时保留证据，核对链上状态，不要换 tag 重签。人工确认后才可 `release --tag TAG --confirm`，释放后不能重播。确认交易、等待索引追平并复核库存后，按原配置运行 `docker compose up -d --no-deps faucet`，再恢复流量。

## 从源码构建

以下两种方式均从仓库根目录执行。独立容器需自行挂载只读数据卷并指定 `--db`，发送与后续查询始终挂载同一个证据卷。

```sh
cargo build --manifest-path faucet/Cargo.toml --release --locked --bin faucet-ops
./faucet/target/release/faucet-ops --help

docker build -f faucet/Dockerfile.ops -t faucet-ops:local faucet/
docker run --rm -v "$PWD/keys:/keys:ro" -v faucet-ops-evidence:/evidence \
  faucet-ops:local cells --secrets /keys/ckb-hot.json
```

## 常用命令

```sh
# 只读盘点（--asset cwbtc 看代币+普通 cell；--db 排除在途批次占用）
faucet-ops cells --secrets /keys/ckb-hot.json --db /var/lib/faucet/pudge-dual.db

# 预拆（线上）：先暂停排空发送器（见上），确认后带 ack 发送；先 dry-run 看计划再加 --send
faucet-ops split --secrets /keys/ckb-hot.json --tag split-20261221 \
  --input <tx_hash>:<index> --outputs 30062,30062 \
  --db /var/lib/faucet/pudge-dual.db --sender-paused-ack --send

# 回收 CKB：把测试收款地址余额一笔转回线上 CKB 热钱包
faucet-ops sweep --secrets /keys/test-recipient.json --to ckt1...线上CKB热钱包... \
  --asset ckb --tag recv-ckb-20261221 --sender-paused-ack --send

# 回收 cWBTC：代币+容量一笔转回线上 cWBTC 热钱包（代币守恒）
faucet-ops sweep --secrets /keys/test-recipient.json --to /keys/cwbtc-hot.json \
  --asset cwbtc --tag recv-cwbtc-20261221 --sender-paused-ack --send

# 跟踪确认 / 响应不明重播（同一存盘字节，绝不重建；status/resend 均带 Pudge 门禁，
# resend 核对节点返回哈希与证据哈希一致）
faucet-ops status --tag split-20261221 --wait 600
faucet-ops resend --tag split-20261221 --sender-paused-ack

# 人工核查后释放某 tag 的待定输入（需显式 --confirm）
faucet-ops release --tag split-20261221 --confirm
```

后续可选增强：跨 tag 的累计费用预算台账（在每次广播前汇总 evidence fee_shannons 并拦截超限），当前由方案的 0.13 CKB 结构上限 + 单笔 0.01 CKB 硬顶 + 人工费用台账共同约束。

`status` 仅在已确认时返回 0，单次查询尚未确认或等待超时返回 3，节点拒绝返回 4。计划/校验/广播/重播任何一步失败都非零退出（便于脚本与 CI 判读）；广播失败时证据与待定台账均已保留，按提示 `status`/`resend`/`release` 处置。

全局参数：`--rpc` / `--indexer`（默认公开 Pudge 端点，每次启动校验链名+钉死创世哈希）、`--min-confirmations`（默认 4）、`--db`（只读打开 faucet SQLite，排除全部保留输入）、`--sender-paused-ack`（所有链上发送入口 `split --send` / `sweep --send` / `resend` 必选的维护确认）、`--cell-dep-file`（缓存 sighash dep，跳过 ~2.3MB 创世块下载）、`--evidence-dir`（证据目录，原生默认 `./faucet-ops-evidence`，镜像通过 `FAUCET_OPS_EVIDENCE_DIR` 默认使用 `/evidence`；证据与 `.pending/` 台账子目录分放，互不覆盖）。

## 安全模型

- **先持久化后广播**：`--send` 时先把签名交易、输入 outpoint、手续费以「唯一临时文件 + fsync + hard_link 原子防覆盖」落盘（`<tag>.json`，同 tag 并发只有一个能成功），再广播。
- **本地估费**。用等长空签名占位计算序列化大小，按大小和 1000 万 cycles 预算中较高的权重加 1000 shannons 余量，从最后一枚输出扣费并检查实际占用容量和 `--max-fee-ckb`（默认 0.01 CKB）。预演不签名，CLI 不向 RPC 提交试签交易。预算无法保证覆盖实际执行成本，节点仍可能拒绝交易。
- **严格节点复核**：所有待花输入必须与节点 `get_live_cell(with_data)` 的 lock/容量/type/data 完全一致，任一不符或 RPC 错误即整体中止（索引滞后/不一致不会静默变成部分回收）。
- **回收守恒**：sweep 输出全部指向 `--to` 目标地址（线上热钱包），来源测试钱包不留找零；代币与容量守恒在广播前校验。
- **私钥不出文件**：密钥只读入内存签名，不打印、不写证据。

### 钱包地址编码与跨版本升级

- 自本版起，`load_secrets` 派生的 `wallet.address` 统一为 CKB2021 Bech32m 长地址（`ckt1qz…`）：`cells` 输出、证据 JSON 的 `wallet_address`（以及 `--to` 传密钥文件路径时的 `destination_address`）、`inventory_snapshot` 均显示长地址。密钥文件里的 `address` 字段仍兼容旧短地址（按锁脚本比对，无需改文件）。长地址与旧短地址解码后是同一锁脚本，链上钱包、UTXO、找零和交易签名完全不变。
- **`.pending/` 台账和 flock 文件名故意继续沿用旧短地址键**（由锁脚本稳定推导为 `is_new=false` 的 Bech32 地址），不随展示地址变成 `ckt1qz…`。因此旧版在持久卷上已写入的 `.pending/ckt1qy…json` 和 `.lock-ckt1qy…` 在新版里保持**完全相同的文件名**：新版 `split`/`sweep` 会读到旧台账中的未结占用并拒绝重复认领输入，与旧进程的 flock 也互斥；`status`/`resend`/`release` 无论证据里的 `ev.wallet_address` 是旧短地址还是新长地址，都会归一到同一个旧短地址台账文件。升级后旧 tag 可直接用新版接续查询、重播或释放，无需迁移或改名台账文件。
- 即便如此，运维上仍不要在同一 evidence 卷上同时并发混跑新旧两版 `faucet-ops` 二进制（跨版本并发运维本身不属于支持场景）。
- **回滚限制**：新版 `status`/`resend`/`release` 兼容新旧证据（长/短 `ev.wallet_address` 都会归一到旧短地址台账）。但若回滚到旧版二进制去处理**新版生成的长地址证据**，旧版仍按证据里的长地址字符串找 `.pending/ckt1qz…json`：此时 `resend` 会因查不到台账而**拒绝重播（fail-closed，不会重播无占用保护的交易）**，`status`/`release` 也清不到 `.pending/ckt1qy…json` 里的原台账项（不会误放占用，但旧台账项需用新版补清）。因此回滚前同样建议先用新版把所有维护 tag 跑到 `Committed` 或 `release` 完毕。

## 验证

- 单元测试（规划/守恒/证据/并发同 tag/待定台账/tag 校验/--db 占用读取/跨版本台账兼容）：`cargo test --offline --locked --bin faucet-ops`（13 项）。
- loopback 端到端（`pudge_stub`：cells → split dry-run/send → CKB sweep → cWBTC sweep → 守恒与防重断言）：
  `cargo test --offline --locked --features local-mock --test ops_cli`。
- 镜像检查使用 `bash faucet/scripts/verify-ops-image.sh faucet-ops:local`（仓库根目录）。
