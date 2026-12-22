# faucet-ops：热钱包运维 CLI（拆分 UTXO / 回收测试币）

`faucet-ops` 是随仓库构建的**第二个二进制**（`faucet/src/bin/faucet_ops.rs`），用于 Pudge 测试网水龙头热钱包的运维操作：预拆独立输入（`split`）与测试币回收（`sweep`）。服务本体（`faucet` 二进制）不含这些管理功能，镜像也不附带。

**默认 dry-run**：不加 `--send` 时只打印计划（输入、输出、预计手续费），不落盘、不广播。

**在线热钱包操作纪律（split/sweep/resend 前必读）**：CLI 与发送器**没有互斥**；对线上热钱包执行 split/sweep/resend 前，必须先在宿主机暂停并排空发送器（`FAUCET_NO_SENDER=true docker compose up -d --no-deps faucet`，并确认 `inventory_snapshot` 无在途批次）。**所有链上发送入口（split --send / sweep --send / resend）统一要求 `--sender-paused-ack` 显式维护确认**，缺省拒绝执行；加 `--db <faucet.db>` 可额外排除在途批次占用。CLI 自带的**待定占用台账**（每钱包一个，位于证据目录下 `.pending/` 子目录，与证据文件命名空间完全隔离）防止两类事故：快照后发送器抢用同一输入、响应不明后换新 tag 重签同一输入。台账属性：内核 flock 文件锁（进程死亡自动释放，无 stale 锁）、claim 与广播/重播在同一把锁内串行（release 无法插入）、原子 check-and-claim（异 tag 占用即拒绝）、**损坏即失败关闭**（绝不当作空台账）、`status` 见到 `Committed` 自动释放该 tag 输入；异常结局由人工核查后 `release --tag X --confirm` 显式释放。注意：**release 后该 tag 的 `resend` 会被拒绝**（输入不再受占用保护，禁止无占用重播）。

## 分发（二进制 / Docker）

```sh
# 本地二进制
cd faucet && cargo build --release --locked --bin faucet-ops
./target/release/faucet-ops --help

# Docker 镜像（仅含 faucet-ops；运行时挂载 0600 密钥只读；证据目录用命名卷持久化）
docker build -f faucet/Dockerfile.ops -t faucet-ops:local faucet/
docker run --rm \
  -v "$PWD/keys:/keys:ro" \
  -v faucet-ops-evidence:/evidence \
  faucet-ops:local cells --secrets /keys/ckb-hot.json --evidence-dir /evidence
```

注意：容器以固定 UID `10001` 运行，宿主机密钥必须**恰好 0600 且属主为 10001**（`chown 10001:10001 key.json && chmod 600 key.json`；`load_secrets` 拒绝任何组/其它权限位，与线上 faucet 一致）。镜像已预建 `/evidence`（属主 10001）并声明为 VOLUME；发送类操作务必挂载**可写**证据卷（`-v faucet-ops-evidence:/evidence --evidence-dir /evidence`），否则 `--rm` 退出后证据丢失。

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

退出码：计划/校验/广播/重播任何一步失败都非零退出（便于脚本与 CI 判读）；广播失败时证据与待定台账均已保留，按提示 `status`/`resend`/`release` 处置。

全局参数：`--rpc` / `--indexer`（默认公开 Pudge 端点，每次启动校验链名+钉死创世哈希）、`--min-confirmations`（默认 4）、`--db`（只读打开 faucet SQLite，排除 `input_occupancies` 在途输入）、`--sender-paused-ack`（所有链上发送入口 `split --send` / `sweep --send` / `resend` 必选的维护确认）、`--cell-dep-file`（缓存 sighash dep，跳过 ~2.3MB 创世块下载）、`--evidence-dir`（证据目录，默认 `./faucet-ops-evidence`；证据与 `.pending/` 台账子目录分放，互不覆盖）。

## 安全模型

- **先持久化后广播**：`--send` 时先把签名交易、输入 outpoint、手续费以「唯一临时文件 + fsync + hard_link 原子防覆盖」落盘（`<tag>.json`，同 tag 并发只有一个能成功），再广播。
- **两阶段手续费**：预置 600 shannons 试签名 → `estimate_cycles` 测重 → 精确费从**最后一枚输出**（找零侧）扣除，超 `--max-fee-ckb`（默认 0.01 CKB）拒绝构造；扣费后按**实际输出 lock/type** 计算占用容量下限（任意目标 lock 均安全）。
- **严格节点复核**：所有待花输入必须与节点 `get_live_cell(with_data)` 的 lock/容量/type/data 完全一致，任一不符或 RPC 错误即整体中止（索引滞后/不一致不会静默变成部分回收）。
- **回收守恒**：sweep 输出全部指向 `--to` 目标地址（线上热钱包），来源测试钱包不留找零；代币与容量守恒在广播前校验。
- **私钥不出文件**：密钥只读入内存签名，不打印、不写证据。

## 验证

- 单元测试（规划/守恒/证据/并发同 tag/待定台账/tag 校验/--db 占用读取）：`cargo test --offline --locked --bin faucet-ops`（9 项）。
- loopback 端到端（`pudge_stub`：cells → split dry-run/send → CKB sweep → cWBTC sweep → 守恒与防重断言）：
  `cargo test --offline --locked --features local-mock --test ops_cli`。
- 发布门禁注意：`faucet/Cargo.toml` 新增 `clap`/`hex` 直接依赖（`faucet-ops` 专用），`faucet/Cargo.lock` 已相应更新；既有 `faucet-test`/`faucet-release` 工作流不受影响（只构建服务镜像）。
