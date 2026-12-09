#!/usr/bin/env python3
"""Pudge 验证工具的模拟 JSON-RPC 服务器（仅用于离线演示，不触达真实网络）。

两个端口：
  --ckb-port     模拟节点 RPC（estimate_cycles / send_transaction / get_transaction /
                 get_block_by_number / get_blockchain_info）
  --indexer-port 模拟索引器（get_cells / get_indexer_tip）

行为由控制文件（--state）驱动，每个请求重新读取：
  {"mode": "accept", "tx_hash": "0x..."}   accept:  send_transaction 返回 tx_hash
  {"mode": "unclear"}                      unclear: 直接断开连接（响应不明）
  {"mode": "reject"}                       reject:  返回 jsonrpc 错误（节点明确拒绝）

get_cells 固定返回两个假 live cell（各 10,000 CKB，无 type、无 data）：
  0xaaaa...aaaa:0 与 0xbbbb...bbbb:0
"""
import json
import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

FAKE_CELL_A = "aa" * 32
FAKE_CELL_B = "bb" * 32
FAKE_CELL_C = "cc" * 32


def fake_cells():
    def cell(tx_hash):
        return {
            "output": {
                "capacity": "0xE8D4A51000",  # 10,000 CKB
                "lock": {
                    "code_hash": "0x9bd7e06f3ecf4be0f2fcd2188b23f1b9fcc88e5d4b65a8637b17723bbda3cce8",
                    "hash_type": "type",
                    "args": "0x0000000000000000000000000000000000000000",
                },
                "type": None,
            },
            "output_data": None,
            "out_point": {"tx_hash": "0x" + tx_hash, "index": "0x0"},
            "block_number": "0x64",
            "tx_index": "0x0",
        }
    return [cell(FAKE_CELL_A), cell(FAKE_CELL_B), cell(FAKE_CELL_C)]


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    state_path = "/nonexistent"

    def log_message(self, *args):  # 静音
        pass

    def _read_state(self):
        try:
            with open(self.state_path) as f:
                return json.load(f)
        except Exception:
            return {"mode": "unclear"}

    def _send_json(self, obj, status=200):
        body = json.dumps(obj).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        try:
            length = int(self.headers.get("content-length", 0))
            req = json.loads(self.rfile.read(length))
        except Exception:
            self._send_json({"jsonrpc": "2.0", "id": 0, "error": {"code": -32700, "message": "parse error"}})
            return
        method = req.get("method", "")
        req_id = req.get("id", 0)
        is_indexer = self.server.server_address[1] == self.server.indexer_port

        if is_indexer:
            if method == "get_cells":
                self._send_json({"jsonrpc": "2.0", "id": req_id,
                                 "result": {"objects": fake_cells(), "last_cursor": "0x"}})
            elif method == "get_indexer_tip":
                self._send_json({"jsonrpc": "2.0", "id": req_id,
                                 "result": {"block_hash": "0x" + "cc" * 32, "block_number": "0x64"}})
            elif method == "get_cells_capacity":
                self._send_json({"jsonrpc": "2.0", "id": req_id,
                                 "result": {"capacity": "0x1D1A94A2000", "block_hash": "0x" + "cc" * 32,
                                            "block_number": "0x64"}})
            else:
                self._send_json({"jsonrpc": "2.0", "id": req_id,
                                 "error": {"code": -32601, "message": f"Method not found: {method}"}})
            return

        # 节点 RPC
        if method == "get_blockchain_info":
            self._send_json({"jsonrpc": "2.0", "id": req_id,
                             "result": {"chain": "ckb_testnet", "is_initial_block_download": False,
                                        "alerts": [], "difficulty": "0x1", "epoch": "0x1",
                                        "median_time": "0x1"}})
        elif method == "estimate_cycles":
            self._send_json({"jsonrpc": "2.0", "id": req_id,
                             "result": {"cycles": "0x192BA0"}})  # 1,650,000
        elif method == "send_transaction":
            state = self._read_state()
            mode = state.get("mode", "unclear")
            if mode == "unclear":
                # 模拟响应不明：不返回任何内容直接断开
                self.close_connection = True
                try:
                    self.connection.shutdown(2)
                    self.connection.close()
                except Exception:
                    pass
                return
            if mode == "reject":
                self._send_json({"jsonrpc": "2.0", "id": req_id,
                                 "error": {"code": -1107,
                                           "message": "PoolRejectedTransactionByMinFeeRate: mock rejection"}})
                return
            if mode == "duplicate":
                # 节点已知该交易（已在池/链上），不是拒绝
                self._send_json({"jsonrpc": "2.0", "id": req_id,
                                 "error": {"code": -1108,
                                           "message": "Duplicate transaction: mock tx already in pool"}})
                return
            self._send_json({"jsonrpc": "2.0", "id": req_id,
                             "result": state.get("tx_hash", "0x" + "00" * 32)})
        elif method == "get_transaction":
            self._send_json({"jsonrpc": "2.0", "id": req_id, "result": {
                "transaction": None,
                "tx_status": {"status": "committed", "block_hash": "0x" + "dd" * 32,
                              "block_number": "0x100", "tx_index": "0x1", "reason": None},
                "cycles": None}})
        elif method == "get_block_by_number":
            self._send_json({"jsonrpc": "2.0", "id": req_id,
                             "result": {"block": None, "cycles": None}})
        else:
            self._send_json({"jsonrpc": "2.0", "id": req_id,
                             "error": {"code": -32601, "message": f"Method not found: {method}"}})


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--ckb-port", type=int, default=18114)
    ap.add_argument("--indexer-port", type=int, default=18115)
    ap.add_argument("--state", required=True)
    args = ap.parse_args()
    Handler.state_path = args.state

    ckb = ThreadingHTTPServer(("127.0.0.1", args.ckb_port), Handler)
    ckb.indexer_port = args.indexer_port
    idx = ThreadingHTTPServer(("127.0.0.1", args.indexer_port), Handler)
    idx.indexer_port = args.indexer_port
    import threading
    threading.Thread(target=idx.serve_forever, daemon=True).start()
    print(f"mock rpc: ckb=127.0.0.1:{args.ckb_port} indexer=127.0.0.1:{args.indexer_port} state={args.state}")
    ckb.serve_forever()


if __name__ == "__main__":
    main()
