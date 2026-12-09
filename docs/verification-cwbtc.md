# Pudge cWBTC 多收款转账验证（Rust）

任务 `164a0d6c70` 交付。验证日期：2026-12-09。对应 `docs/architecture.md` 第 5、7 节「链上技术验证」的 cWBTC 部分。

## 1. 环境与本任务测试钱包

- RPC：`https://testnet.ckb.dev`，`get_blockchain_info` 返回 `chain = ckb_testnet`（Pudge），非 initial block download。
- SDK：`ckb-sdk = 5.1.0`（crates.io 最新发布版，2026-03-17 发布）。源码复核版本对照：`1fbf3d4`（架构文档固定）与 `v5.1.0` 的 `src/tx_builder/udt/mod.rs` **逐字节一致**。
- 本任务专用测试钱包（私钥仅存本地 `secrets/pudge_key.txt`，0600，不入库）：
  - 地址 `ckt1qzda0cr08m85hc8jlnfp3zer7xulejywt49kt2rr0vthywaa50xwsqgytmz5rhypnxa7md4yq2m5w4ljdmywfyce3lnry`
  - lock：secp256k1_blake160_sighash_all，args `0x045ec541dc8199bbedb6a402b74757f26ec8e493`
- 收款人 A/B 地址（各自独立密钥，存 `secrets/recipient_a.txt` / `secrets/recipient_b.txt`）。
- 资产来源：cWBTC 走公开领取口 `https://faucet-cwbtc.ckb.dev/api/claims`（无需私钥，每笔 100 cWBTC）；CKB 走 `offckb deposit --network testnet <addr> 10000`。offckb 输出的临时中转私钥未保存、未使用。

## 2. cWBTC type script 与 cell dep 核对（任务第 1 步）

固定参数（与 `cwbtc-faucet/src/config.ts @ 11ea764`、`faucet-cwbtc.ckb.dev/guide.html` 两处一致）：

| 项 | 值 |
| --- | --- |
| type.code_hash | `0x25c29dc317811a6f6f3985a7a9ebc4838bd388d19d0feeecf0bcd60f6c0975bb` |
| type.hash_type | `type` |
| type.args | `0x9a1086531ed6dc69e0bd44cef5278e03faf3015b31aff60b08fb87663ce8507100000000`（32B owner lock hash + 4B 扩展 `0x00000000`，xUDT RFC52 格式） |
| cell dep | `0xbf6fb538763efec2a70a6a3dcb7242787087e1030c4e7d86585bc63a9d337f5f#0`，dep_type `code` |

链上验证（工具 `hashcheck`，用 ckb-types 官方 molecule 哈希）：

- dep cell live，`get_live_cell` 返回 data 33696 字节；
- dep cell 自身 type script hash = `0x25c29dc3…0975bb`，**与 cWBTC type code_hash 完全一致** → hash_type=type 的寻码关系成立（dep cell 即代码 cell，其上 type 为 TYPE_ID）；
- 现有水龙头 worker 的真实交易（如 `0x815f9485966a…`）cell deps 恰为 `bf6f…#0(code)` + sighash dep_group `f8de…#0`，与本验证两笔交易一致；
- cWBTC cell 的 type script hash = `0x569e6b14…3a72`（args 前缀为 owner lock hash，符合 xUDT）。

结论：type script 与 cell dep 固定无误，可作为实现常量。

## 3. 链上多收款验证（任务第 2 步）

工具：仓库根目录 crate `cwbtc-verify`，用 ckb-sdk 5.1.0 高层 UDT builder `SudtTransactionBuilder`（`transaction/builder/sudt.rs`），`set_sudt_type_script` 传完整 cWBTC type script，`SudtHandler::new_with_customize` 注入 cWBTC cell dep；收款输出固定 200 CKB（沿用现有水龙头配置）；费率默认 1000 shannon/KB；签名 `TransactionSigner` + sighash 单签。

### 交易 1：单 cWBTC 输入、双收款

- 哈希 `0xa4e6d7b978c446078814879ab388eace7acda1efbd9343b2c94876d8cb9f62ed`（block 23330316）
- 输入：cWBTC cell `815f…#0`（100 cWBTC / 200 CKB）+ 普通 CKB cell `add9…#0`（9999.999 CKB）
- 输出：A 30 cWBTC @ 200 CKB；B 40 cWBTC @ 200 CKB；代币找零 30 cWBTC @ 146 CKB（最小占用容量，sender lock）；容量找零 9653.99898914 CKB（无 type）
- 代币守恒：10000000000 = 3000000000 + 4000000000 + 3000000000 ✓
- 容量守恒/手续费：入 1019999900000 − 出 1019999898914 = **1086 shannons** ✓
- 签名交易体积 **1082 字节**；estimate_cycles 与池内 cycles 均为 **1663103**；广播到上链约 **9.1 秒**，确认时 1 个区块确认
- cell deps 与现有 worker 形状一致（bf6f#0 code + sighash dep_group）

### 交易 2：两个小 cWBTC 输入合并、双收款

- 哈希 `0x02084c3b127cebecae796a44d317604b8b9e4a6e7a1ef8dbd8cae2566ccbbec0`（block 23330375）
- 输入：cWBTC `9792…#0`（100 cWBTC）+ cWBTC `a4e6…#2`（30 cWBTC，交易 1 的找零）+ 普通 CKB `a4e6…#3`（9653.99898914 CKB）——**builder 自动合并两枚小额代币输入**（单笔 30 不足以支付收款 80，迭代累加至 130 ≥ 80 停止）
- 输出：A 35 cWBTC @ 200 CKB；B 45 cWBTC @ 200 CKB；代币找零 50 cWBTC @ 146 CKB；容量找零 9453.99897776 CKB
- 代币守恒：13000000000 = 3500000000 + 4500000000 + 5000000000 ✓
- 手续费 **1138 shannons**；体积 **1134 字节**；cycles **1663103**；广播到上链约 **18.2 秒**

每个收款输出的 lock（secp256k1 sighash 测试网 code_hash + 各收款人 args）、type（cWBTC 完整脚本）、代币数量、容量均逐输出打印核对（见上方数据与 `evidence/*.json` 全量签名交易）。

## 4. 现有 builder 对多小额输入的胜任度（任务第 3 步）

SDK 内有两个 UDT builder，行为不同：

1. **低层 `UdtTransferBuilder`（`src/tx_builder/udt/mod.rs`，即架构文档复核的那个）**
   - 注释自述 *"we will assume there is only one udt cell identify by type_script and sender"*；
   - 代码只取 `sender_cells[0]`，代币输入总量只按这一枚计算，其余同 type 发送方 cell 被忽略 → **无法合并多枚小额代币输入**；自身也不做容量/手续费平衡。
   - 该文件在固定复核版本 `1fbf3d4` 与最新发布 `v5.1.0` 间无变化。

2. **高层 `SudtTransactionBuilder`（`src/transaction/builder/sudt.rs`，v5.x 新 API，examples/sudt_send.rs 使用）**
   - 支持完整 type script 覆盖（`set_sudt_type_script`）+ 自定义 cell dep（`SudtHandler::new_with_customize`）；
   - 迭代代币输入直到累计额 ≥ 输出总额（sudt.rs `build` 内 `inputs_sudt_amount >= outputs_sudt_amount` 分支），自动添加代币找零输出与容量找零、费用平衡；
   - 交易 2 已在链上实证：合并 100 + 30 两枚小额输入，金额守恒、依赖正确、找零正确。

结论：**不需要为「合并多个小额 cWBTC 输入」自研 builder**——锁定 ckb-sdk 5.1.0 后，高层 `SudtTransactionBuilder` 已胜任，架构文档第 5 节「补上多输入选币」的预判可以收窄为「直接采用高层 builder + 完整 type/dep 注入」。仍缺口的是**应用层选币与输入占用**（按 outpoint 占用、批间防重、库存视图），属后续实现范围，不在本验证范围。

### 注意事项 / 风险

- cWBTC args 尾部 4 字节扩展为 `0x00000000`，当前按普通 UDT 处理即通过链上验证；若未来发行方使用非零扩展（RCE 等），需重新评估。
- 收款输出最小占用容量实测 146 CKB（16 字节数据）；沿用 200 CKB 配置留有余量。
- 选币顺序由 indexer 返回顺序决定，首枚不足的合并行为已验证；构造结果需应用层复核守恒后再签发（本工具已逐输出打印供核对）。

## 5. 复跑

```bash
cargo build
cargo run -- keygen    # 生成/显示专用钱包（PUDGE_KEY_FILE 可覆盖路径）
cargo run -- info      # 核对链名、type script、cell dep、dep cell 哈希
cargo run -- balance   # 列出 live cells、cWBTC 逐 cell 金额
cargo run -- send <addr1> <amt1> <addr2> <amt2> [--ckb-cap N] [--no-send]
cargo run -- inspect <tx_hash>   # 轮询确认并打印守恒/手续费/cycles/体积
```

环境变量：`CKB_RPC_URL`（默认 `https://testnet.ckb.dev`）、`PUDGE_KEY_FILE`（默认 `secrets/pudge_key.txt`）。补资：`offckb deposit --network testnet <addr> 10000`；cWBTC 走 faucet-cwbtc 公开 API（地址冷却 10 分钟、日限 3 笔）。

## 6. 证据清单

- 签名交易 JSON：`evidence/tx_a4e6d7b9….json`、`evidence/tx_02084c3b….json`
- 领取交易：cWBTC claim#1 `0x815f9485966a5d214bf8ab0a95538481dc1ea5603d4d1d9da93a464a9d7b5b45`、claim#2 `0x979215fe22e01731b1feb51e3ace749f8f6be4bf277d9f9d900ea381d3b9e0a4`；CKB 入账 `0xadd9da32563d0c7bc8b6093bbfabcb06b1017154ac5430d3fab7e6498bb067c4`
- 链上独立核查入口：`https://pudge.explorer.nervos.org/transaction/<hash>`
