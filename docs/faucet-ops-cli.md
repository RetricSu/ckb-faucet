# faucet-ops：热钱包运维 CLI（外部补仓 / 拆分 UTXO / 回收测试币）

`faucet-ops` 是随仓库构建的**第二个二进制**（`faucet/src/bin/faucet_ops.rs`），用于 Pudge 测试网水龙头热钱包的运维操作：外部出资钱包一笔多输出补仓/预拆备货（`replenish`）、热钱包原地预拆独立输入（`split`）与测试币回收（`sweep`）。服务本体（`faucet` 二进制）不含这些管理功能，运行时服务镜像也不附带（独立运维镜像 `Dockerfile.ops` 提供 `faucet-ops`）。

**默认 dry-run**：不加 `--send` 时只打印计划（来源签名钱包、输入、输出、找零、预计手续费），不签名、不落盘、不占输入台账、不广播。

> **日常补仓/预拆优先用 `replenish`**：外部出资钱包直转目标热钱包 lock，与线上发送器输入集合 100% 不相交，**不需要暂停发送器、不需要重启容器、不需要 `--sender-paused-ack`，也不需要热钱包私钥文件**，与 #25 的运行时动态暂停需求解耦（`split` 退化为少数场景的兜底工具，见下文「热钱包维护窗口」）。

## 在部署机执行

Kubernetes 中按需运行运维镜像，使用同版本的独立镜像 digest。参照 [Kubernetes 运维任务](kubernetes-deployment.md#运维任务) 配置 Job。

正式版本使用独立镜像 `ghcr.io/ckb-devrel/ckb-faucet-ops`（公开包，可匿名拉取）。更新部署目录的 Compose 文件并在已有 `.env` 中设置与服务同一版本的 `FAUCET_OPS_IMAGE`，生产环境固定到运维镜像自己的 digest。`replenish --asset cwbtc`（cWBTC 代币补仓）从 **`v0.1.9`** 起包含在运维镜像中（`v0.1.8` 及更早镜像的 `replenish` 仅支持 `--asset ckb`；`main` 的 `compose.yaml` / `.env.example` 默认 `FAUCET_OPS_IMAGE` 已指向 `ckb-devrel` 的 `v0.1.10`）。外部运维机直接跑本地源码构建的 `faucet-ops` 也可执行 `replenish`（不依赖线上服务镜像版本）。以下命令在 `faucet/` 目录执行。直接指定服务名会启用 `ops` profile，日常 `docker compose up -d` 不会启动维护容器。

```sh
docker compose --profile ops pull faucet-ops
docker compose run --rm faucet-ops cells --secrets /run/secrets/ckb-hot.json
# 双资产部署还可以盘点 cWBTC
docker compose run --rm faucet-ops cells --asset cwbtc --secrets /run/secrets/cwbtc-hot.json
```

Compose 复用服务的 RPC、indexer、密钥和只读数据卷，通过 `FAUCET_OPS_DB` 指定线上 SQLite。所有仍在 `input_occupancies` 中的输入都被排除，包括已拒绝但待人工核查的批次。数据库打不开时停止操作。镜像默认把证据和 `.pending/` 台账写入 `/evidence`。同一钱包必须使用同一份持久卷（默认 `pudge-faucet-ops-evidence`），不可在另一台主机用空卷重试。Linux 默认 UID 为 10001，密钥应归运行用户所有且权限为 0600。

### 热钱包维护窗口（仅 `split` / `sweep` 及其 `resend`）

> **不适用 `replenish`**：本节维护窗口只针对花**热钱包自身** UTXO 的 `split`（原地拆分）和 `sweep`（回收热钱包/与热钱包有共用输入风险时的回收；常规测试钱包回收虽锁不相交，仍沿用既有 `--sender-paused-ack` 门槛）。`replenish` 花的是**外部出资钱包**的 UTXO，无需执行本节任何停发/恢复步骤。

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

## `--secrets` 密钥文件 JSON 格式与权限

`cells` / `split` / `sweep` / `replenish` 的 `--secrets`（以及 `--to` 传密钥文件路径时）统一读取 `load_secrets` 定义的格式。**它与服务端启动热钱包读取的是同一份加载器、同一个 JSON 结构**：服务本体 `faucet` 的 CKB / cWBTC 热钱包（`pudge.rs` 与 `pudge_cwbtc.rs`）、`inventory_snapshot`、`faucet-ops` 全部调用 `faucet::pudge::load_secrets`；在 Compose 里 `faucet` 与 `faucet-ops` 挂载的也是同一个 `/run/secrets/ckb-hot.json`（以及双资产时的 `/run/secrets/cwbtc-hot.json`），`.env` 里配的 `FAUCET_CKB_SECRET_FILE` / `FAUCET_CWBTC_SECRET_FILE` 就是同一个宿主 JSON 文件的路径。所以**起服务的热钱包 JSON 可以直接拿给 `faucet-ops` 用，无需改格式**（区别只在于 `replenish` 设计上让 `--secrets` 传**外部出资钱包**、热钱包只给 `--to` 公开地址）。格式本身是裸私钥 JSON，**不是加密 keystore，也不接受助记词**：

```json
{
  "private_key": "0x<64位十六进制私钥>",
  "address": "ckt1qz...该私钥对应的钱包地址..."
}
```

字段与校验规则（与 `faucet/src/pudge.rs` `PudgeSecretsFile` / `load_secrets` 严格一致）：

- **`private_key`（必填）**：32 字节 secp256k1 私钥的 hex 字符串，64 个十六进制字符，带 `0x` 前缀或不带都可以。`ckb-cli` 默认生成的加密 keystore 文件（含 `crypto`/`CipherText` 等字段）**不能直接传**，需先导出为上面的裸 hex 形式。
- **`address`（字段名必须存在，值可为空字符串 `""`）**：
  - 填地址时：必须是该私钥对应的钱包地址，`ckt1qy…` 旧短地址和 `ckt1qz…` CKB2021 长地址都接受（按解码后的 lock script 比对，字符串编码不同不算不匹配）；地址与私钥推导不符直接报错退出。
  - 填 `""` 时：只按 `private_key` 推导地址（后续输出统一显示 `ckt1qz…` 长地址）。
  - **易踩坑**：`PudgeSecretsFile` 的 `address` 是必填 `String`，所以**只写 `private_key`、把 `"address"` 键整个省掉会报 JSON 解析失败**；想只按私钥推导时请显式写 `"address": ""`。多余的顶层字段会被忽略。
- **文件权限**：必须是常规文件且权限位 `mode & 0o077 == 0`（即 `chmod 600` 或 `chmod 400`），否则直接报错拒绝。原生 Linux Docker 容器以非 root（默认 UID/GID `10001`）运行时，还要保证容器用户能读该文件（`chown 10001:10001 <file> && chmod 600 <file>`）。
- **私钥来源与落盘建议**：
  - 如果手上有裸 hex 私钥（如 `ckb-cli account export` 导出的 hex 私钥、自己的钱包备份）：用编辑器写入上面的 JSON，**立即 `chmod 600`**；避免把私钥直接贴在命令行参数里（会留在 shell history / `ps`）。
  - 本地开发/离线演练可用 `offckb accounts` 打印的 `privkey` 与 `address` 直接组成该 JSON（**offckb 内置账户私钥公开已知，仅限本地 devnet 测试，绝不能放真实资产**）。
  - **静态加密保管与临时解密使用**：CLI 没有密码短语提示，不能直接把 `gpg`/`age` 等加密文件传给 `--secrets`。日常可把上述 `0600` JSON 加密归档存放；需要执行时先临时解密到受控目录（目录 `0700`、文件 `0600`）并传给 `--secrets`，完成发送与 `status` 确认后立即安全删除临时明文文件（如 `rm -P`），只保留密文。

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

# 外部补仓 / 预拆备货（日常首选，无需 --sender-paused-ack、无需热钱包私钥文件）：
# 先 dry-run 核对计划，再加 --send 广播
faucet-ops replenish \
  --secrets /keys/source-funding-wallet.json \
  --to ckt1qz...线上CKB热钱包地址... \
  --asset ckb \
  --outputs 30062,30062,30062,30062 \
  --tag replenish-20261225-01
faucet-ops replenish \
  --secrets /keys/source-funding-wallet.json \
  --to ckt1qz...线上CKB热钱包地址... \
  --asset ckb --outputs 30062,30062,30062,30062 \
  --tag replenish-20261225-01 --send

# 糖参数 --count N --amount X（与 --outputs 互斥；--count 与 --amount 必须成对）：
faucet-ops replenish --secrets /keys/source-funding-wallet.json \
  --to ckt1qz...线上CKB热钱包地址... \
  --asset ckb --count 20 --amount 30062 --tag replenish-20261225-02 --send

# 给 cWBTC 热钱包补「普通 CKB 容量/手续费」（缺口 C；仍是 --asset ckb，--to 填 cWBTC 热钱包地址）：
faucet-ops replenish --secrets /keys/source-funding-wallet.json \
  --to ckt1qz...cWBTC热钱包地址... \
  --asset ckb --outputs 5000,5000 --tag replenish-cwbtc-cap-01 --send

# 给 cWBTC 热钱包补「Pudge cWBTC 代币」（缺口 B；--asset cwbtc）：
# --token-amount 单位是 cWBTC（代币数量），--cell-capacity 单位是 CKB（每枚 cell 容量，≥146），切勿混淆。
# 下面表示 10 枚「每枚 100 cWBTC、每枚携带 200 CKB 容量」的代币 cell，先 dry-run 再加 --send：
faucet-ops replenish --secrets /keys/cwbtc-holder-wallet.json \
  --to ckt1qz...cWBTC热钱包地址... \
  --asset cwbtc --count 10 --token-amount 100 --cell-capacity 200 \
  --tag replenish-cwbtc-token-01
faucet-ops replenish --secrets /keys/cwbtc-holder-wallet.json \
  --to ckt1qz...cWBTC热钱包地址... \
  --asset cwbtc --count 10 --token-amount 100 --cell-capacity 200 \
  --tag replenish-cwbtc-token-01 --send
faucet-ops status --tag replenish-cwbtc-token-01 --wait 600
faucet-ops resend --tag replenish-cwbtc-token-01   # 仅在响应不明/中断时：重播原存盘字节，绝不重建

# 跟踪确认 / 响应不明或中断续跑重播（同一存盘字节，绝不重建；均带 Pudge 门禁并核对返回哈希）：
# replenish 的 status / resend / release 均无需 --sender-paused-ack；split/sweep 的 resend 仍需 ack
faucet-ops status --tag replenish-20261225-01 --wait 600
faucet-ops resend --tag replenish-20261225-01

# split / sweep 重播（热钱包或既有 ack 维护路径）
faucet-ops status --tag split-20261221 --wait 600
faucet-ops resend --tag split-20261221 --sender-paused-ack

# 人工核查后释放某 tag 的待定输入（需显式 --confirm）
faucet-ops release --tag split-20261221 --confirm
```

## `replenish`：外部出资钱包一笔多输出直转（补仓 + 预拆合并）

语义：`--secrets` 指定**外部出资钱包**（储备/运维/外部持币钱包，0600 JSON），`--to` 指定**目标热钱包的 Pudge `ckt1...` 地址字符串**；一笔交易向目标 lock 产出 N 枚**精确指定面额与容量**的输出（`--asset ckb` 为普通 CKB cell，`--asset cwbtc` 为固定 Pudge cWBTC xUDT 代币 cell），并向**出资钱包自身 lock** 退回合规找零，手续费只从最后一枚普通 CKB 找零里扣（指定面额与目标 cell 容量始终精确）。

- **参数（严格区分资产与单位，互不混用）**：
  - `--asset`：默认 `ckb`，可选 `ckb` 或 `cwbtc`。
    - `--asset ckb`（原生 CKB 补仓 / 缺口 A 与缺口 C）：面额二选一：`--outputs a,b,...`（逗号分隔 CKB 面额，单枚 `≥61` CKB，输出数量 `N ≥ 1`，允许只补 1 枚）或 `--count N --amount X`（`1 ≤ N ≤ 1000`；`--count` 与 `--amount` 必须成对出现，且与 `--outputs` 互斥）。输出为普通 CKB（无 type、空 data）。**禁止**同时传 `--token-amount` / `--cell-capacity`（直接报错）。
    - `--asset cwbtc`（Pudge cWBTC 代币补仓 / 缺口 B）：**必须且只能**用 `--count N --token-amount T --cell-capacity C` 三参数组合：
      - `--count N`：目标代币 cell 枚数，`1 ≤ N ≤ 1000`（必填；仅给 `--count` 不给另外两个参数也会报错）。
      - `--token-amount T`：**每枚 cell 的代币数量，单位是 cWBTC（不是 CKB）**。十进制定点精确解析，最多 8 位小数（1 base = `0.00000001 cWBTC`，1 cWBTC = `10^8` base），必须 `>0` 且 base 累加不超过 `u64`；拒绝 9 位及以上小数、科学计数法（如 `1e2`）、零和负数，绝不用 `f64` 四舍五入。例如 `--token-amount 100` = 每枚 `10,000,000,000` base。
      - `--cell-capacity C`：**每枚目标代币 cell 携带的 CKB 容量，单位是 CKB（不是 cWBTC）**。十进制定点精确解析（最多 8 位小数），必须 **`≥146` CKB**（cWBTC 代币 cell 最小占用下限），并且 `finalize` 会按目标 `--to` 锁脚本实际 `occupied_capacity` 再复核（自定义大 args 锁脚本若实际占用更高，容量不足会拒绝）。
      - `--outputs` 和 `--amount` 是 CKB 面额参数，**对 `--asset cwbtc` 禁用**（传了直接报错，不会把 CKB 数字当成 cWBTC 数量）。
  - `--max-fee-ckb`：单笔手续费硬上限，默认 `0.01` CKB。所有 CKB 金额参数（`--outputs`、`--amount`、`--cell-capacity`、`--max-fee-ckb`）与 `--token-amount` 统一采用**十进制定点精确解析**：最多 8 位小数，超过 8 位小数或科学计数法直接报错。`--max-fee-ckb` 上限在构造时强制检查，超上限直接失败。
  - `--protect-address <ckt1地址>`（可重复传入）：额外的热钱包公开地址保护列表。`replenish`（含 `--asset ckb` 与 `--asset cwbtc`）除了拒绝「目标 lock == 出资 lock」的自转，还会拒绝**出资 lock 等于任何受保护热钱包 lock** 的情况（防止误把线上热钱包 A 的密钥当 `--secrets` 去给热钱包 B 免停服“补仓”）。此外在运维容器内会自动保护已存在的 `/run/secrets/ckb-hot.json`、`/run/secrets/cwbtc-hot.json` 以及 `FAUCET_PUDGE_SECRETS` / `FAUCET_PUDGE_CWBTC_SECRETS` 环境变量指向的已存在密钥文件（只推导公开 lock 用于拒绝，绝不用于签名；文件确实不存在 `NotFound` 时跳过、不要求热钱包密钥文件在场；但若路径存在性检查返回非 `NotFound` 错误如父目录无权限 `EACCES`，或路径不是常规文件/密钥读取失败，均 fail-closed 报错中止，绝不把“检查不了”当成“没挂载”）。在外部运维机上运行时，建议显式带上 `--protect-address <CKB热钱包地址> --protect-address <cWBTC热钱包地址>` 双保险。
- **选币与边界**：共同过滤条件为「已满足 `--min-confirmations`、未被 `--db` `input_occupancies` 占用、且未被本 `--evidence-dir` 下 `.pending` 台账认领」。
  - `--asset ckb`：只选普通 CKB cell，按容量从大到小（同容量按 outpoint 字典序）确定性贪心选取，用最少输入枚数覆盖 N 个面额 + ≥61 CKB 找零 + 手续费；精确手续费（两阶段估费 + 固定余量）若高于预置 600 shannons 预算导致找零不足，自动按同一顺序补入额外普通 CKB 输入（目标输出容量不足或手续费超上限则立即失败，不乱补输入）。
  - `--asset cwbtc`：只选两类合法 cell——固定 Pudge cWBTC type script（`code_hash=0x25c29dc317811a6f6f3985a7a9ebc4838bd388d19d0feeecf0bcd60f6c0975bb`、`hash_type=type`、36 字节 args、`data` 恰 16 字节小端且代币数量 `>0`）的代币 cell，以及普通 CKB cell（无 type、空 data）；其他 type script 或畸形 data 一律跳过。代币输入按「代币数量从大到小、容量从大到小、outpoint 字典序」排序取**最少枚数前缀**凑够 `N × T` 代币；普通 CKB 输入按容量从大到小取最少枚数前缀，补足目标容量/代币找零容量缺口 + ≥61 CKB 普通找零 + 预置手续费，再用精确手续费 `finalize` 复核（仅普通找零临界不足时按序追加普通 CKB 输入）。计划或 dry-run 输出都会打印「每枚代币 cWBTC 数量 / 每枚 CKB 容量 / 枚数 N / 找零明细 / 输入列表 / 预计手续费」以及「未确认 / `--db` 占用 / `.pending` 认领 / 非目标资产或零代币」跳过原因摘要。
  - 两种资产选中的每一枚输入都会经节点 `get_live_cell` 严格复核 lock/capacity/type/data，任一不符或 RPC 报错即整体中止。
- **找零规则（只回出资钱包，不留粉尘）**：找零回到**出资钱包自己**（`--to` 目标热钱包只收到恰好 N 枚指定面额/容量的目标 cell，绝不收到找零）。
  - `--asset ckb`：恰好 1 枚普通 CKB 找零，扣除预置/精确手续费后 `<61 CKB`（或低于实际占用）直接拒绝。
  - `--asset cwbtc`：区分两种找零，均**只回出资钱包 lock**：
    1. **代币找零**：仅当 `Σ代币输入 > N × T` 时产生 **1 枚**；数据为剩余代币数量的 16 字节小端，固定 cWBTC type script；容量不低于 `146 CKB` 与实际占用容量（容量优先承接代币输入自带容量的剩余部分，不足部分由普通 CKB 输入补足）。当 `Σ代币输入 == N × T`（精确命中）时**不产出代币找零 cell**，代币输入自带的多余容量并入普通 CKB 找零。
    2. **普通 CKB 找零**：始终有且仅有 **1 枚**（最后一枚输出，`type=null`、`data` 为空），手续费从这里扣，扣除精确手续费后容量必须 `≥61 CKB` 且不低于出资钱包锁脚本的实际占用容量。
    任何低于最小占用的粉尘找零都会被拒绝（报错非零退出），既不并入指定面额、也不把找零塞给目标热钱包。
- **交易依赖与守恒不变量（`--send` 前强制复核）**：`cell_deps` 同时包含创世解析的 sighash dep 与固定 cWBTC code dep（`0xbf6fb538763efec2a70a6a3dcb7242787087e1030c4e7d86585bc63a9d337f5f#0`、`dep_type=code`，来自 `pudge_cwbtc::cwbtc_cell_dep()`），witness 采用标准单 sighash 锁组签名结构（1 份 65 字节签名 lock + 其余输入空 witness）。广播前（dry-run 也执行）逐笔断言：目标前 N 枚输出面额/容量/type 精确且回 `dest_lock`、找零方向与最小容量合规、输入全为合法目标资产/普通 CKB cell、**代币守恒**（`Σ代币输入 == Σ目标代币输出 + Σ代币找零`，零增发零烧毁）、**容量守恒**（`Σ容量输入 == Σ容量输出 + fee_shannons`）以及 `fee_shannons ≤ --max-fee-ckb`。
- **为什么不需要 `--sender-paused-ack` / 停发送器**：所有输入都来自出资钱包 lock，线上发送器只挑热钱包 lock 的 UTXO，两边输入集合天然 100% 不相交；同时 CLI 拒绝 `--to` 与 `--secrets` 推导 lock 相同的自转（那等于原地拆热钱包 cell，必须走 `split` 维护窗口）。
- **大额 / 多批补仓与容量自检（2026-12-27 真实链实测补充）**：
  - **目标 CKB 容量由出资钱包承担**：`--asset cwbtc` 热钱包收到的 `N × cell-capacity` CKB 容量全部来自出资钱包输入（代币 cell 自带容量优先承接、不足部分由出资钱包普通 CKB 输入补足），热钱包只进不出；出资钱包普通找零必须 `≥61 CKB`（扣除手续费后）且代币找零容量 `≥146 CKB`。选 `--count` 前先用下面口径估算普通 CKB 是否够（或直接 dry-run 看精确计划/缺口报错）：
    - 有代币找零时：`普通 CKB 最低需求 ≈ max(0, N×C - 输入代币cell容量合计 + 146) + 61 + 预置手续费(0.000006 CKB)`（其中 `N×C` 单位都是 CKB）；估算误差以 `finalize_detail` 精确序列化估费为准。
    - **实测案例**：某出资钱包在补过一次后只剩 1 枚 `5,453.99869323 CKB` 普通 cell 和 1 枚 `146 CKB` 容量的代币找零 cell。此时补 `--count 100 --token-amount 1000 --cell-capacity 200`（100 枚 × 200 CKB = `20,000 CKB` 目标容量），dry-run 报需普通 CKB `20,061.000006 CKB`、**缺约 `14,607 CKB`** 而拒绝；即使 `--cell-capacity` 降到下限 `146` 也需 `14,661.000006 CKB`。改为 **`--count 10 --token-amount 10000 --cell-capacity 200`**（10 枚 × 10,000 cWBTC = **同样总额 100,000 cWBTC**，但目标容量总额降为 `2,000 CKB`）后 dry-run 与 `--send` 均顺利通过。
  - **面额大小与 cell 枚数取舍**：`--count` 单笔上限 `1000`。补同样代币总量时，少枚大面额（如 10 枚 × 10,000 cWBTC）占用容量和交易体积更小，但线上每次发放固定 100 cWBTC，发送器首次组批需切分大 cell 并产生找零，**找零 cell 需重新等满 4 确认才可再花**；面向高频连续发放备货，优先用标准发放面额多枚（如 `--token-amount 100 --cell-capacity 200`）增加独立 UTXO 输入位。
  - **多批连续补仓需等前批找零确认**：出资钱包若原有 cell 不多、主要靠上一批找零继续补下一批，注意上一批找零在满 `--min-confirmations`（默认 **4**）前不会被自动选币选中（否则下一笔会报「代币不足 / 普通 CKB 容量不足」并安全拒绝）。多批时**每批用不同 `--tag`**、**共用同一个 `--evidence-dir`**，上一笔 `status` 到 `Committed` 后确认已满 4 个确认再发下一笔（Pudge 约 8 秒一块，4 确认约半分钟到一分钟）。
  - **大额单笔手续费**：手续费按最终交易序列化大小估算，默认硬顶 `--max-fee-ckb 0.01`。`--count` 接近 1000 时交易变大，若估费超过 `--max-fee-ckb` 会在签名/广播前直接失败退出（绝不超上限发送），确认费用合理后可显式调大 `--max-fee-ckb`。
- **闭环与中断续跑（`ckb` 与 `cwbtc` 完全一致）**：`--send` 只用出资钱包私钥签名，沿用 `<tag>.json` 原子防覆盖落盘（记录 `kind="replenish"`、`asset`（`"ckb"` 或 `"cwbtc"`）、输入 outpoint/容量/代币 base、每个输出的容量与 `token_base`、锁归属、`fee_shannons` 等公开字段）→ `.pending/<出资钱包>.json` 台账认领（台账项记录 `tag`、`tx_hash`、`kind` 等字段，按出资钱包 lock 稳定键）→ 广播并核对节点返回哈希与本地 `tx_hash` 一致 → `status` 确认后自动清台账 / 响应不明或进程中断后 `resend` 重播原字节 / 人工核查后 `release --tag ... --confirm` 释放。`status` 在查询链上状态前先本地解码 `tx_hex` 并校验 `blake2b_256(raw_tx) == ev.tx_hash`（防止把证据里的 `tx_hash` 篡改成另一笔已确认交易后误清原交易在途占用），返回 `Committed` 时在 `WalletLock` 内只清除 `tag`、`tx_hash` 与 `tx_hex` 实际输入 outpoint **全部匹配**的台账项（任一同 tag 台账项不符则报错保留全部占用）。免 `--sender-paused-ack` 重播要求**证据 `kind` 与台账每一项认领记录的 `kind` 同时为 `"replenish"`**（防止篡改证据 JSON 的 `kind` 让已认领的 `split`/`sweep` 免 ack 重播；旧版台账无 `kind` 字段时同样 fail-closed 要求 ack），且来源 lock 当前未命中本机已挂载/环境配置的受保护热钱包。此外，`resend` 在广播前还会校验证据公开元数据与存盘 `tx_hex` 一致（输入 outpoint 逐一匹配、每个输出容量与 `token_base` 逐一匹配、`asset` 必须是合法值且与实际交易是否含 cWBTC 代币输出及 cWBTC code dep 一致、`fee_shannons` 与输入输出容量差一致）——因此**篡改证据 `asset`（如 `cwbtc` 改成 `ckb` 或未知值）同样直接失败退出，不会绕过保护，也绝不会触发按新参数重建交易**（`resend` 始终只重发存盘 `tx_hex` 原字节）。旧版 `asset="ckb"` 证据无需迁移即可被新版 `status`/`resend`/`release` 正常处理。
- **未认领证据窗口（fail-closed）**：`--send` 先原子写 `<tag>.json` 再在 flock 内原子认领 `.pending`。若进程恰在这两步之间被 SIGKILL，或认领时发现输入已被其他 tag 抢占：证据文件已存在但**台账没有该 tag 的认领**，`status` 查链返回 `Unknown`（退出码 3），`resend` 会因台账缺失或归属冲突**拒绝重播**（台账完全无此输入时报 `不在待定台账…`；输入已被其他 tag 认领时报 `现属 tag … 与证据 tag … 不符`——都是正确的防双花保护，绝不重播无台账保护或归他人占用的输入）。处置方式：核对链上 `get_transaction`/`get_live_cell` 确认该 `tx_hash` 未被节点接收（并查明输入实际被哪个 tag 认领，勿动他人占用），确认未上链后**换一个新 tag** 重新 dry-run 发起；旧 `<tag>.json` 留档不覆盖。

### 在容器 / 部署机或独立运维机上执行 `replenish`

出资钱包私钥**完全不必放到线上服务器**：`faucet-ops` 只连节点 RPC 与 indexer（`--rpc` / `--indexer`），在任何能访问 Pudge 节点的机器上都能执行；也不需要热钱包私钥文件（`--to` 直接传 `ckt1` 地址字符串），在不连接服务 SQLite 时可省略 `--db`。

若在部署机上用 Compose 运维容器执行，只额外只读挂载**出资钱包** JSON（沿用 `FAUCET_OPS_DB` 只读库排除保留输入；共享同一持久证据卷 `ops-evidence` 保证 `.pending` 与证据连续）：

```sh
cd faucet
docker compose run --rm \
  -v "/absolute/path/to/source-funding-wallet.json:/keys/source-funding.json:ro" \
  faucet-ops replenish \
    --secrets /keys/source-funding.json \
    --to ckt1qz...线上热钱包地址... \
    --asset ckb --outputs 30062,30062,30062,30062 \
    --tag replenish-20261225-01
# 核对计划后追加 --send（不要加 --sender-paused-ack，也不需要停服）
```

注意：Linux 原生 Docker 下 `source-funding.json` 需对容器 UID（默认 `10001`）可读且文件权限位满足 `0600` 校验（如 `chown 10001:10001` + `chmod 600`）；`--evidence-dir` 使用镜像默认 `/evidence`（命名卷持久化），不要在另一台主机或另一个空证据卷上对同一出资钱包另起新 tag 重复补同一批输入（链上未确认前换机/换卷重签属于跨实例双花风险，与发送器约束同理）。

`status` 仅在已确认时返回 0，单次查询尚未确认或等待超时返回 3，节点拒绝返回 4。计划/校验/广播/重播任何一步失败都非零退出（便于脚本与 CI 判读）；广播失败时证据与待定台账均已保留，按提示 `status`/`resend`/`release` 处置。

后续可选增强：跨 tag 的累计费用预算台账（在每次广播前汇总 evidence fee_shannons 并拦截超限），当前单笔费用由 `--max-fee-ckb`（默认 0.01 CKB）硬顶 + 人工费用台账约束。

**当前范围与边界**：
- `--asset cwbtc` 仅支持固定的 **Pudge cWBTC** type script（`code_hash`/`args` 钉死常量），不支持任意其他 xUDT/sUDT 代币类型；热钱包普通 CKB 容量补充仍走 `--asset ckb`。
- **不自动触发补仓**：`faucet-ops` 始终是人工授权后显式运行的 CLI，服务守护进程不会自动调用它。
- **跨机/跨卷 `.pending` 边界不变**：`.pending` 台账只保护共享同一 `--evidence-dir` 的进程；不同机器或不同空证据卷之间仍需运维纪律避免对同一出资钱包并发补资。
- **真实链验证状态（2026-12-27 已补齐并发布 `v0.1.9`）**：PR #32 交付当时仅在 `pudge_stub` 完成离线验证；此后已①发布包含 `replenish --asset cwbtc` 的运维镜像 `ghcr.io/retricsu/ckb-faucet-ops:v0.1.9`（GitHub Actions `faucet-release` run `52066646339` 全绿），②经人类授权在 Pudge 测试网对线上 cWBTC 热钱包完成真实链 `--asset cwbtc --send` 实测两笔，均 `Committed` 并满 4 确认、逐枚 `get_live_cell` 核验 `live` 与面额/容量/lock 精确匹配、代币零增发零烧毁且找零只回出资钱包：
  - 小额标准面额 `--count 2 --token-amount 100 --cell-capacity 200`（+200 cWBTC）：`tx_hash = 0x9987747163958bc29337cfd6d8bbc5f8bb713e86c6ba91757bebc59487be8cd1`（block `23521843`，fee `2,705` shannons），报告见 [`../evidence/replenish-cwbtc-live-report-2026-12-27.md`](../evidence/replenish-cwbtc-live-report-2026-12-27.md)。
  - 少枚大额总量 `--count 10 --token-amount 10000 --cell-capacity 200`（10 × 10,000 cWBTC = +100,000 cWBTC）：`tx_hash = 0x7690dba3b6e55cea62fa85a225805b07f2bff20379c9e76f120ccf0914d0a666`（block `23522267`，fee `3,794` shannons），报告见 [`../evidence/replenish-cwbtc-10x10000-live-report-2026-12-27.md`](../evidence/replenish-cwbtc-10x10000-live-report-2026-12-27.md)。
  - 说明：两次线上真实链实测均由授权的外部出资钱包在独立运维机发起（无 `--sender-paused-ack`、未停线上发送器、未使用热钱包私钥），补后「线上发送器实际切分发出新补 cell」的自然出金未额外制造测试领取单验证；后续每次生产补仓仍须按 runbook 走人工审批授权，不因已完成演练而免除单次授权。

全局参数：`--rpc` / `--indexer`（默认公开 Pudge 端点，每次启动校验链名+钉死创世哈希）、`--min-confirmations`（默认 4）、`--db`（只读打开 faucet SQLite，排除全部保留输入）、`--sender-paused-ack`（仅 `split --send` / `sweep --send` 及这两类 tag 的 `resend` 必选；`replenish --send` 从不检查该参数；replenish 的 `resend` 在证据与台账 `kind` 均为 `replenish` 且来源非本机当前受保护热钱包时不需要该参数，若台账/证据不符或命中当前受保护热钱包则仍需 `--sender-paused-ack`）、`--cell-dep-file`（缓存 sighash dep，跳过 ~2.3MB 创世块下载）、`--evidence-dir`（证据目录，原生默认 `./faucet-ops-evidence`，镜像通过 `FAUCET_OPS_EVIDENCE_DIR` 默认使用 `/evidence`；证据与 `.pending/` 台账子目录分放，互不覆盖）。

## 安全模型

- **先持久化后广播**：`--send` 时先把签名交易、输入 outpoint、手续费以「唯一临时文件 + fsync + hard_link 原子防覆盖」落盘（`<tag>.json`，同 tag 并发只有一个能成功），再广播。
- **本地估费**。用等长空签名占位计算序列化大小，按大小和 1000 万 cycles 预算中较高的权重加 1000 shannons 余量，从最后一枚输出扣费并检查实际占用容量和 `--max-fee-ckb`（默认 0.01 CKB）。预演不签名，CLI 不向 RPC 提交试签交易。预算无法保证覆盖实际执行成本，节点仍可能拒绝交易。
- **严格节点复核**：所有待花输入必须与节点 `get_live_cell(with_data)` 的 lock/容量/type/data 完全一致，任一不符或 RPC 错误即整体中止（索引滞后/不一致不会静默变成部分回收）。
- **回收守恒**：sweep 输出全部指向 `--to` 目标地址（线上热钱包），来源测试钱包不留找零；代币与容量守恒在广播前校验。
- **外部出资隔离（replenish，含 ckb 与 cwbtc）**：只读出资钱包 0600 密钥文件签名，拒绝目标 lock 与出资 lock 相同，也拒绝出资 lock 命中 `--protect-address` 或容器内已挂载热钱包密钥（`/run/secrets/*`、`FAUCET_PUDGE_SECRETS` 等）推导出的受保护 lock；目标只收 N 枚精确指定面额（和指定 CKB 容量）的 cell，找零（普通 CKB 找零或代币找零+普通 CKB 找零）只回出资钱包且拒绝粉尘找零；广播前按最终输出逐枚校验面额、方向、代币守恒、`Σ输入容量 = Σ输出容量 + 手续费`、手续费上限与实际占用容量；自动选币预先跳过 `.pending` 已认领 outpoint，并在广播前于钱包 flock 内原子认领（与 `split`/`sweep` 共用同一台账命名空间）。
- **私钥不出文件**：密钥只读入内存签名，不打印、不写证据。

### 钱包地址编码与跨版本升级

- 自本版起，`load_secrets` 派生的 `wallet.address` 统一为 CKB2021 Bech32m 长地址（`ckt1qz…`）：`cells` 输出、证据 JSON 的 `wallet_address`（以及 `--to` 传密钥文件路径时的 `destination_address`）、`inventory_snapshot` 均显示长地址。密钥文件里的 `address` 字段仍兼容旧短地址（按锁脚本比对，无需改文件）。长地址与旧短地址解码后是同一锁脚本，链上钱包、UTXO、找零和交易签名完全不变。
- **`.pending/` 台账和 flock 文件名故意继续沿用旧短地址键**（由锁脚本稳定推导为 `is_new=false` 的 Bech32 地址），不随展示地址变成 `ckt1qz…`。因此旧版在持久卷上已写入的 `.pending/ckt1qy…json` 和 `.lock-ckt1qy…` 在新版里保持**完全相同的文件名**：新版 `split`/`sweep`/`replenish` 共用同一套台账命名空间与 flock（`replenish` 自动选币按来源出资钱包的旧短地址键预过滤 `.pending` 已认领 outpoint，并在广播前原子认领时再强校验一次）；`status`/`resend`/`release` 无论证据里的 `ev.wallet_address` 是旧短地址还是新长地址，都会归一到同一个旧短地址台账文件。升级后旧 tag 可直接用新版接续查询、重播或释放，无需迁移或改名台账文件。
- 即便如此，运维上仍不要在同一 evidence 卷上同时并发混跑新旧两版 `faucet-ops` 二进制（跨版本并发运维本身不属于支持场景）。
- **回滚限制**：新版 `status`/`resend`/`release` 兼容新旧证据（长/短 `ev.wallet_address` 都会归一到旧短地址台账）。但若回滚到旧版二进制去处理**新版生成的长地址证据**，旧版仍按证据里的长地址字符串找 `.pending/ckt1qz…json`：此时 `resend` 会因查不到台账而**拒绝重播（fail-closed，不会重播无占用保护的交易）**，`status`/`release` 也清不到 `.pending/ckt1qy…json` 里的原台账项（不会误放占用，但旧台账项需用新版补清）。因此回滚前同样建议先用新版把所有维护 tag 跑到 `Committed` 或 `release` 完毕。

## 验证

- 单元测试（规划/精确十进制 CKB 与 cWBTC 解析及 u64 溢出边界/互斥参数/守恒/replenish ckb 与 cwbtc 选币与精确手续费补足/cwbtc 代币与容量守恒及粉尘拒绝/证据 `asset` 绑定防篡改/replenish 后置不变量/证据/并发同 tag/待定台账 kind 与旧版兼容/tag 校验/--db 占用读取/跨版本台账兼容）：`cargo test --locked --manifest-path faucet/Cargo.toml`（其中 `faucet-ops` 单元测试 28 项）。
- loopback 端到端（`pudge_stub`）：
  - `ops_split_and_sweep_against_stub`：cells → split dry-run/send → resend → CKB sweep → cWBTC sweep → 守恒与防重断言；
  - `ops_replenish_against_stub`：`--asset ckb` replenish 负向门禁 → 默认 dry-run 零落盘零广播 → `--count/--amount` `--send` 无 ack 直发并确认 → 目标热钱包新增恰好 N 枚精确面额 cell、找零回出资钱包精确核对 → SIGKILL 中断续跑 `resend`（含 `kind`/台账防篡改、同字节重播不重复入账、旧证据兼容）→ `.pending` 隔离 → tag 防覆盖 → 容量/手续费守恒 → `release` 闭环；
  - `ops_replenish_cwbtc_against_stub`：`--asset cwbtc` 负向门禁（代币不足、普通 CKB 容量不足、`--cell-capacity` 低于 146 CKB、9 位小数/科学计数法/零/u64 溢出代币数量拒绝、跨资产参数混用拒绝、手续费上限、0600 权限、自转、`--protect-address` 与热钱包密钥/env 自动保护作 `--secrets` 拒绝）→ dry-run 单位分离展示且零落盘零台账零广播 → `--send`（无 ack、只传目标公开地址不碰热钱包私钥）`status` 到 `Committed` 清台账，目标热钱包新增恰好 N 枚精确面额与容量代币 cell、普通找零回出资钱包 → 含代币找零（50 cWBTC）+ 普通找零的交易 SIGKILL 中断 → tag 防覆盖与 `.pending` 预过滤 → 篡改证据 `kind`/`asset`、篡改/删除台账 `kind` 全部 fail-closed 零广播 → 无 ack `resend` 多次原字节重播且不重复入账 → 代币找零与普通找零精确回到出资钱包、源钱包剩余代币与手续费/容量/代币守恒精确核对 → `release` 闭环与释放后拒绝 `resend`。
  - 运行命令：`cargo test --locked --manifest-path faucet/Cargo.toml --features local-mock`（全量 `local-mock` 测试通过），以及 `bash faucet/scripts/verify-inventory-replenishment.sh`（离线库存盘点与人工补仓演练 PASS）。
- 镜像检查使用 `bash faucet/scripts/verify-ops-image.sh faucet-ops:local`（仓库根目录，需 Docker daemon）。
