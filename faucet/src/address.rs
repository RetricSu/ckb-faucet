//! Pudge (CKB testnet) address parsing and normalization to lock script.
//!
//! Accepts the encodings ckb-sdk 5.1.0 produces for testnet:
//!   - CKB2021 new format (bech32m): `0x00 | code_hash(32) | hash_type | args`
//!   - legacy short secp256k1-blake160 (bech32): `0x01 | 0x00 | args(20)`
//!   - legacy full-data (bech32):     `0x02 | code_hash(32) | args`
//!   - legacy full-type (bech32):     `0x04 | code_hash(32) | args`
//!
//! Recipient identity is the normalized lock script, so a legacy short address
//! and the CKB2021 full address of the same key occupy one quota share.
//! Legacy multisig / anyone-can-pay short indexes are rejected in this version.

use crate::bech32::{self, Variant};

/// Testnet secp256k1-blake160-sighash-all lock type-script hash (ckb-sdk SIGHASH_TYPE_HASH).
pub const SIGHASH_CODE_HASH: [u8; 32] = [
    0x9b, 0xd7, 0xe0, 0x6f, 0x3e, 0xcf, 0x4b, 0xe0, 0xf2, 0xfc, 0xd2, 0x18, 0x8b, 0x23, 0xf1,
    0xb9, 0xfc, 0xc8, 0x8e, 0x5d, 0x4b, 0x65, 0xa8, 0x63, 0x7b, 0x17, 0x72, 0x3b, 0xbd, 0xa3,
    0xcc, 0xe8,
];

const HRP_TESTNET: &str = "ckt";

/// hash_type values: 0=data, 1=type, 2=data1, 4=data2 (3 is reserved/invalid).
pub const HASH_TYPE_DATA: u8 = 0;
pub const HASH_TYPE_TYPE: u8 = 1;

/// hash_type bytes accepted in CKB2021 new-format addresses.
pub const SUPPORTED_HASH_TYPES: [u8; 4] = [0, 1, 2, 4];

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LockScript {
    pub code_hash: [u8; 32],
    pub hash_type: u8,
    pub args: Vec<u8>,
}

impl LockScript {
    /// Build a legacy short secp256k1-blake160 address for `args` (test helper).
    pub fn short_address(args: &[u8; 20]) -> String {
        let mut payload = Vec::with_capacity(22);
        payload.push(0x01);
        payload.push(0x00);
        payload.extend_from_slice(args);
        bech32::encode(HRP_TESTNET, &payload, Variant::Bech32)
    }

    /// Build a CKB2021 new-format (bech32m) full address (test helper).
    pub fn new_full_address(code_hash: &[u8; 32], hash_type: u8, args: &[u8]) -> String {
        let mut payload = Vec::with_capacity(34 + args.len());
        payload.push(0x00);
        payload.extend_from_slice(code_hash);
        payload.push(hash_type);
        payload.extend_from_slice(args);
        bech32::encode(HRP_TESTNET, &payload, Variant::Bech32m)
    }

    /// The standard Pudge secp256k1-blake160 sighash lock (architecture §3:
    /// "首版沿用 Pudge 标准 secp256k1 地址"): correct code_hash, hash_type
    /// `type`, 20-byte args. Both legacy-short and CKB2021-full encodings
    /// normalize to this lock.
    pub fn standard_sighash_lock(args: &[u8]) -> Option<LockScript> {
        if args.len() == 20 {
            Some(LockScript {
                code_hash: SIGHASH_CODE_HASH,
                hash_type: HASH_TYPE_TYPE,
                args: args.to_vec(),
            })
        } else {
            None
        }
    }

    /// Whether this lock is the standard Pudge secp256k1 sighash lock.
    pub fn is_standard_sighash(&self) -> bool {
        self.code_hash == SIGHASH_CODE_HASH && self.hash_type == HASH_TYPE_TYPE && self.args.len() == 20
    }
}

/// Parse a Pudge address into its normalized lock script.
pub fn parse_pudge_address(s: &str) -> Result<LockScript, String> {
    let (hrp, payload, variant) = bech32::decode(s)?;
    if hrp != HRP_TESTNET {
        return Err(format!("wrong network hrp '{hrp}', expected '{HRP_TESTNET}' (Pudge testnet)"));
    }
    let first = *payload.first().ok_or("empty payload")?;
    match (variant, first) {
        (Variant::Bech32m, 0x00) => {
            // CKB2021: 0x00 | code_hash(32) | hash_type(1) | args
            if payload.len() < 34 {
                return Err("truncated CKB2021 payload".into());
            }
            let hash_type = payload[33];
            if !SUPPORTED_HASH_TYPES.contains(&hash_type) {
                return Err(format!("unknown hash_type {hash_type}"));
            }
            Ok(LockScript {
                code_hash: payload[1..33].try_into().expect("length checked"),
                hash_type,
                args: payload[34..].to_vec(),
            })
        }
        (Variant::Bech32, 0x01) => {
            // legacy short: 0x01 | code_hash_index | args
            if payload.len() < 2 {
                return Err("truncated short payload".into());
            }
            match payload[1] {
                0x00 => {
                    if payload.len() != 22 {
                        return Err("short sighash args must be 20 bytes".into());
                    }
                    Ok(LockScript {
                        code_hash: SIGHASH_CODE_HASH,
                        hash_type: HASH_TYPE_TYPE,
                        args: payload[2..].to_vec(),
                    })
                }
                other => Err(format!(
                    "unsupported short code_hash_index 0x{other:02x} (multisig/anyone-can-pay not accepted yet)"
                )),
            }
        }
        (Variant::Bech32, 0x02) => legacy_full(&payload, HASH_TYPE_DATA),
        (Variant::Bech32, 0x04) => legacy_full(&payload, HASH_TYPE_TYPE),
        _ => Err(format!(
            "unsupported address payload 0x{first:02x} for {variant:?}"
        )),
    }
}

fn legacy_full(payload: &[u8], hash_type: u8) -> Result<LockScript, String> {
    // 0x02/0x04 | code_hash(32) | args
    if payload.len() < 33 {
        return Err("truncated full payload".into());
    }
    Ok(LockScript {
        code_hash: payload[1..33].try_into().expect("length checked"),
        hash_type,
        args: payload[33..].to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Vectors produced with ckb-sdk 5.1.0 (examples/addr_dump.rs in the root crate),
    // lock = secp256k1-blake160 sighash with args 0xab*20.
    const SHORT_LEGACY: &str = "ckt1qyq2h2at4w46h2at4w46h2at4w46h2at4w4ss72hhz";
    const SHORT_AS_NEW_FULL: &str = "ckt1qzda0cr08m85hc8jlnfp3zer7xulejywt49kt2rr0vthywaa50xwsqdt4w46h2at4w46h2at4w46h2at4w46h2ctv4n4g";
    const FULL_DATA_LEGACY: &str = "ckt1q2da0cr08m85hc8jlnfp3zer7xulejywt49kt2rr0vthywaa50xw32at4w46h2at4w46h2at4w46h2at4w46kvdzdmj";
    const FULL_TYPE_LEGACY: &str = "ckt1qjda0cr08m85hc8jlnfp3zer7xulejywt49kt2rr0vthywaa50xw32at4w46h2at4w46h2at4w46h2at4w46knh78d9";
    const FULL_NEW_BECH32M: &str = "ckt1qzda0cr08m85hc8jlnfp3zer7xulejywt49kt2rr0vthywaa50xwsq9t4w46h2at4w46h2at4w46h2at4w46h2cp2fexz";
    const MAINNET_SHORT: &str = "ckb1qyq2h2at4w46h2at4w46h2at4w46h2at4w4sdm5gm7";
    const SHORT2: &str = "ckt1qyqyysjzgfpyysjzgfpyysjzgfpyysjzgfpq29p0jm";

    fn expected_lock() -> LockScript {
        LockScript {
            code_hash: SIGHASH_CODE_HASH,
            hash_type: HASH_TYPE_TYPE,
            args: vec![0xab; 20],
        }
    }

    #[test]
    fn sdk_vectors_decode_to_same_lock() {
        for v in [SHORT_LEGACY, SHORT_AS_NEW_FULL, FULL_TYPE_LEGACY] {
            assert_eq!(parse_pudge_address(v).unwrap(), expected_lock(), "{v}");
        }
        // full-data encodings differ only in hash_type
        let mut lock = expected_lock();
        lock.hash_type = HASH_TYPE_DATA;
        for v in [FULL_DATA_LEGACY, FULL_NEW_BECH32M] {
            assert_eq!(parse_pudge_address(v).unwrap(), lock, "{v}");
        }
    }

    #[test]
    fn rejects_non_pudge_and_garbage() {
        assert!(parse_pudge_address(MAINNET_SHORT).is_err());
        assert!(parse_pudge_address("ckt1qqqqqqqq").is_err());
        assert!(parse_pudge_address("not an address").is_err());
        // uppercase rejected
        assert!(parse_pudge_address(&SHORT2.to_uppercase()).is_err());
    }

    #[test]
    fn test_helper_encodes_valid_addresses() {
        let addr = LockScript::short_address(&[0x42; 20]);
        assert_eq!(addr, SHORT2);
        assert_eq!(parse_pudge_address(&addr).unwrap().args, vec![0x42; 20]);
    }

    #[test]
    fn new_format_hash_type_values() {
        // 0 (data), 1 (type), 2 (data1), 4 (data2) decode; 3 is reserved and rejected.
        for ht in [0u8, 1, 2, 4] {
            let addr = LockScript::new_full_address(&SIGHASH_CODE_HASH, ht, &[0xabu8; 20]);
            let lock = parse_pudge_address(&addr).unwrap_or_else(|e| panic!("ht={ht}: {e}"));
            assert_eq!(lock.hash_type, ht);
        }
        let bad = LockScript::new_full_address(&SIGHASH_CODE_HASH, 3, &[0xabu8; 20]);
        assert!(parse_pudge_address(&bad).is_err(), "hash_type 3 must be rejected");
        let bad = LockScript::new_full_address(&SIGHASH_CODE_HASH, 5, &[0xabu8; 20]);
        assert!(parse_pudge_address(&bad).is_err());
    }

    #[test]
    fn standard_sighash_lock_check() {
        let lock = LockScript {
            code_hash: SIGHASH_CODE_HASH,
            hash_type: HASH_TYPE_TYPE,
            args: vec![0xab; 20],
        };
        assert!(lock.is_standard_sighash());
        // legacy short and CKB2021 full of the same key both normalize to it
        assert!(parse_pudge_address(SHORT_LEGACY).unwrap().is_standard_sighash());
        assert!(parse_pudge_address(SHORT_AS_NEW_FULL).unwrap().is_standard_sighash());
        // wrong hash_type (data) or wrong code_hash or wrong args length: not standard
        let mut l = lock.clone();
        l.hash_type = HASH_TYPE_DATA;
        assert!(!l.is_standard_sighash());
        let mut l = lock.clone();
        l.code_hash = [0xcc; 32];
        assert!(!l.is_standard_sighash());
        let mut l = lock.clone();
        l.args = vec![0xab; 21];
        assert!(!l.is_standard_sighash());
    }
}
