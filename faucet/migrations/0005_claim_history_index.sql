-- 全局领取历史按资产筛选 + id 倒序 keyset 分页（docs/global-claim-history-design.md）。
CREATE INDEX IF NOT EXISTS idx_claims_asset_id ON claims (asset, id);
