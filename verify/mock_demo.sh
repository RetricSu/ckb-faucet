#!/usr/bin/env bash
# 模拟 RPC 演示：发送前持久化、占用语义、resend 重播、拆分手续费口径。
# 用法: verify/mock_demo.sh   （需先 cargo build；不触达真实网络）
set -u
cd "$(dirname "$0")/.."
ROOT="$PWD"
BIN=./verify/target/debug/pudge-batch-verify
EVDIR=verify/evidence-mock
STATE=$EVDIR/mock-state.json
A=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
B=$(python3 -c "print('bb'*32)")
ARGS="--rpc http://127.0.0.1:28114 --indexer http://127.0.0.1:28115 --secrets .secrets/mock.toml --evidence-dir $EVDIR --cell-dep-file verify/testdata/sighash-cell-dep.json"
R1=ckt1qyqy6llyr65nc8sdrlr42cmrgfnqvrnux8uqscll5f
R2=ckt1qyqr2pnxsa9hhku4yttamrl7rw3eekyq97xq6gunhw

pkill -f mock_rpc.py 2>/dev/null; sleep 0.5
rm -rf "$EVDIR"; mkdir -p "$EVDIR"
printf '{"mode":"unclear"}\n' > "$STATE"
python3 verify/mock_rpc.py --ckb-port 28114 --indexer-port 28115 --state "$ROOT/$STATE" > "$EVDIR/mock.log" 2>&1 &
MOCK_PID=$!
sleep 1

step() { echo; echo "===== $* ====="; }

step "0) mock 钱包（专用，私钥不入库）"
[ -f .secrets/mock.toml ] || $BIN --secrets .secrets/mock.toml gen-key >/dev/null
echo ok

step "1) 响应不明: batch --send 断连"
$BIN $ARGS batch --tag mock-unclear --inputs $A:0 --recipients "$R1:100,$R2:100" --send
echo "exit=$?（预期非 0）"
echo "-- evidence 已在发送前持久化（signed_tx + tx_hash）:"
python3 - <<EOF
import json
d=json.load(open("$EVDIR/mock-unclear.json"))
print("tx_hash:", d["tx_hash"])
print("signed_tx saved:", d.get("signed_tx") is not None)
EOF
echo "-- occupied（响应不明后输入保持占用）:"; cat "$EVDIR/occupied.json"

step "2) 按原哈希查链 + resend 重播保存的交易字节"
HASH=$(python3 -c "import json;print(json.load(open('$EVDIR/mock-unclear.json'))['tx_hash'])")
printf '{"mode":"accept","tx_hash":"0x%s"}\n' "$HASH" > "$STATE"
$BIN $ARGS resend --tag mock-unclear
$BIN $ARGS status --tag mock-unclear --wait 1 | head -2

step "3) 节点明确拒绝: 输入占用被释放"
printf '{"mode":"reject"}\n' > "$STATE"
$BIN $ARGS batch --tag mock-reject --inputs $B:0 --recipients "$R1:100,$R2:100" --send
echo "exit=$?（预期非 0）"
echo "-- occupied（bbbb 应不存在、aaaa 仍在）:"; cat "$EVDIR/occupied.json"

step "4) split 余量保留为找零 + 手续费上限"
printf '{"mode":"accept","tx_hash":"0x%s"}\n' "$(python3 -c "import json;print(json.load(open('$EVDIR/mock-reject.json'))['tx_hash'])")" > "$STATE"
$BIN $ARGS split --tag mock-split --input $B:0 --outputs 4900,4900 --max-fee-ckb 0.01 --send
$BIN $ARGS status --tag mock-split --wait 1 >/dev/null
python3 - <<'EOF'
import json
d=json.load(open("verify/evidence-mock/mock-split.json"))
inp=round(d['inputs'][0]['capacity_ckb']*1e8)
outs=round(sum(o['capacity_ckb'] for o in d['outputs'])*1e8)
chg=round(d['change_ckb']*1e8)
assert inp-outs-chg == d['fee_shannons'], "fee != in-out-change"
assert d['fee_shannons'] <= 0.01*1e8
print(f"OK: fee {d['fee_shannons']} shannons == in-out-change; change {d['change_ckb']} CKB 回到钱包")
EOF

kill $MOCK_PID 2>/dev/null
echo; echo "演示完成（全部数据为模拟，未触达真实网络）"
