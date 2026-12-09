#!/usr/bin/env bash
# 模拟 RPC 演示（不触达真实网络）：发送安全语义、标签不可重建覆盖、resend 原字节重播。
# 证据与状态全部写入 mktemp 临时目录，结束后自动清理；只杀本脚本启动的 mock PID。
set -u
cd "$(dirname "$0")/.."
ROOT="$PWD"
BIN=./verify/target/debug/pudge-batch-verify
TMP=$(mktemp -d /tmp/pudge-mock-evidence.XXXXXX)
STATE=$TMP/mock-state.json
A=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
B=$(python3 -c "print('bb'*32)")
C=$(python3 -c "print('cc'*32)")
ARGS="--rpc http://127.0.0.1:28114 --indexer http://127.0.0.1:28115 --secrets .secrets/mock.toml --evidence-dir $TMP --cell-dep-file verify/testdata/sighash-cell-dep.json"
R1=ckt1qyqy6llyr65nc8sdrlr42cmrgfnqvrnux8uqscll5f
R2=ckt1qyqr2pnxsa9hhku4yttamrl7rw3eekyq97xq6gunhw
R3=ckt1qyqxmnjqd8m237ygepd260ny9nly60jkmzrs52qsp0
R4=ckt1qyq9zv7y27jgec4atk22mvf6g2438kxhczxsjkyrls

cleanup() { kill "${MOCK_PID:-0}" 2>/dev/null; rm -rf "$TMP"; }
trap cleanup EXIT

step() { echo; echo "===== $* ====="; }

[ -f .secrets/mock.toml ] || $BIN --secrets .secrets/mock.toml gen-key >/dev/null
printf '{"mode":"unclear"}\n' > "$STATE"
python3 verify/mock_rpc.py --ckb-port 28114 --indexer-port 28115 --state "$STATE" > "$TMP/mock.log" 2>&1 &
MOCK_PID=$!
disown $MOCK_PID 2>/dev/null || true
sleep 1

step "1) 响应不明: batch --send 断连"
$BIN $ARGS batch --tag mock-unclear --inputs $A:0 --recipients "$R1:100,$R2:100" --send
echo "exit=$?（预期非 0）"
cp "$TMP/mock-unclear.json" "$TMP/mock-unclear.before.json"
echo "-- 证据发送前已持久化；输入保持占用:"
python3 - "$TMP" <<'EOF'
import json, sys
d = json.load(open(f"{sys.argv[1]}/mock-unclear.json"))
print("tx_hash:", d["tx_hash"], "| signed_tx saved:", d.get("signed_tx") is not None)
print("occupied:", json.load(open(f"{sys.argv[1]}/occupied.json")))
EOF

step "2) 同标签改收款重建 -> 必须拒绝，证据/哈希/占用不变"
$BIN $ARGS batch --tag mock-unclear --inputs $A:0 --recipients "$R3:100,$R4:100" --send
echo "exit=$?（预期非 0：拒绝重建覆盖）"
python3 - "$TMP" <<'EOF'
import json, sys
before = json.load(open(f"{sys.argv[1]}/mock-unclear.before.json"))
after = json.load(open(f"{sys.argv[1]}/mock-unclear.json"))
assert before["tx_hash"] == after["tx_hash"], "tx_hash 被改动！"
assert before["signed_tx"] == after["signed_tx"], "signed_tx 被覆盖！"
assert after["outputs"] == before["outputs"], "outputs 被改动！"
occ = json.load(open(f"{sys.argv[1]}/occupied.json"))
assert "aa"*32 + ":0" in occ
print("OK: 哈希、签名交易、输出均未变；输入仍占用")
EOF

step "3) resend 原字节重播（mock 回正确哈希）"
HASH=$(python3 -c "import json;print(json.load(open('$TMP/mock-unclear.json'))['tx_hash'])")
printf '{"mode":"accept","tx_hash":"0x%s"}\n' "$HASH" > "$STATE"
$BIN $ARGS resend --tag mock-unclear
$BIN $ARGS status --tag mock-unclear --wait 1 | head -2

step "4) 节点明确拒绝: 输入占用被释放"
printf '{"mode":"reject"}\n' > "$STATE"
$BIN $ARGS batch --tag mock-reject --inputs $B:0 --recipients "$R1:100,$R2:100" --send
echo "exit=$?（预期非 0）"
echo "-- occupied（bbbb 应不存在、aaaa 仍在）:"; cat "$TMP/occupied.json"

step "5) split 余量保留为找零 + 手续费上限"
printf '{"mode":"accept","tx_hash":"0x%s"}\n' "$(python3 -c "import json;print(json.load(open('$TMP/mock-reject.json'))['tx_hash'])")" > "$STATE"
$BIN $ARGS split --tag mock-split --input $B:0 --outputs 4900,4900 --max-fee-ckb 0.01 --send
$BIN $ARGS status --tag mock-split --wait 1 >/dev/null
python3 - "$TMP" <<'EOF'
import json, sys
d = json.load(open(f"{sys.argv[1]}/mock-split.json"))
inp = round(d['inputs'][0]['capacity_ckb']*1e8)
outs = round(sum(o['capacity_ckb'] for o in d['outputs'])*1e8)
chg = round(d['change_ckb']*1e8)
assert inp-outs-chg == d['fee_shannons'], "fee != in-out-change"
assert d['fee_shannons'] <= 0.01*1e8
print(f"OK: fee {d['fee_shannons']} shannons == in-out-change; change {d['change_ckb']} CKB 回钱包")
EOF

step "6) Duplicate/已知交易: 视为已提交，输入不释放"
printf '{"mode":"duplicate"}\n' > "$STATE"
$BIN $ARGS batch --tag mock-dup --inputs $C:0 --recipients "$R1:100,$R2:100" --send
echo "exit=$?（预期 0：节点已知该交易）"
python3 - "$TMP" <<'EOF'
import json, sys
occ = json.load(open(f"{sys.argv[1]}/occupied.json"))
assert "cc"*32 + ":0" in occ, "Duplicate 被当作拒绝释放了输入！"
d = json.load(open(f"{sys.argv[1]}/mock-dup.json"))
print("OK: 输入保持占用; submitted_at =", d["submitted_at"])
EOF

echo; echo "演示完成：临时目录 $TMP 已随退出清理；mock 进程已结束。"
