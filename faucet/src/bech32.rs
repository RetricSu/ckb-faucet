//! Minimal bech32/bech32m codec (BIP-0173 / BIP-0350) for CKB address decoding.
//! Only what the faucet needs: decode with checksum verification, and an
//! encoder used by tests to mint arbitrary recipient addresses.

const CHARSET: &[u8; 32] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";

const BECH32_CONST: u32 = 1;
const BECH32M_CONST: u32 = 0x2bc8_30a3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    Bech32,
    Bech32m,
}

fn polymod(values: &[u8]) -> u32 {
    let generator = [0x3b6a_57b2u32, 0x2650_8e6d, 0x1ea1_19fa, 0x3d42_33dd, 0x2a14_62b3];
    let mut chk: u32 = 1;
    for &v in values {
        let b = chk >> 25;
        chk = (chk & 0x01ff_ffff) << 5 ^ u32::from(v);
        for (i, &g) in generator.iter().enumerate() {
            if (b >> i) & 1 == 1 {
                chk ^= g;
            }
        }
    }
    chk
}

fn hrp_expand(hrp: &str) -> Vec<u8> {
    let bytes = hrp.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() * 2 + 1);
    out.extend(bytes.iter().map(|b| b >> 5));
    out.push(0);
    out.extend(bytes.iter().map(|b| b & 0x1f));
    out
}

fn verify_checksum(hrp: &str, data: &[u8]) -> Option<Variant> {
    let mut exp = hrp_expand(hrp);
    exp.extend_from_slice(data);
    match polymod(&exp) {
        BECH32_CONST => Some(Variant::Bech32),
        BECH32M_CONST => Some(Variant::Bech32m),
        _ => None,
    }
}

fn create_checksum(hrp: &str, data: &[u8], variant: Variant) -> Vec<u8> {
    let constant = match variant {
        Variant::Bech32 => BECH32_CONST,
        Variant::Bech32m => BECH32M_CONST,
    };
    let mut exp = hrp_expand(hrp);
    exp.extend_from_slice(data);
    exp.extend_from_slice(&[0u8; 6]);
    let mod_ = polymod(&exp) ^ constant;
    (0..6).map(|i| ((mod_ >> (5 * (5 - i))) & 0x1f) as u8).collect()
}

pub fn convert_bits(data: &[u8], from: u32, to: u32, pad: bool) -> Option<Vec<u8>> {
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    let mut out = Vec::new();
    let maxv: u32 = (1 << to) - 1;
    for &value in data {
        let v = u32::from(value);
        if (v >> from) != 0 {
            return None;
        }
        acc = (acc << from) | v;
        bits += from;
        while bits >= to {
            bits -= to;
            out.push(((acc >> bits) & maxv) as u8);
        }
    }
    if pad {
        if bits > 0 {
            out.push(((acc << (to - bits)) & maxv) as u8);
        }
    } else if bits >= from || ((acc << (to - bits)) & maxv) != 0 {
        return None;
    }
    Some(out)
}

/// Decode a bech32/bech32m string into (hrp, payload bytes, variant).
pub fn decode(s: &str) -> Result<(String, Vec<u8>, Variant), String> {
    // CKB addresses can exceed the bech32 spec's 90-char suggestion (full
    // payloads with long args), so only bound pathological inputs.
    if s.len() > 120 {
        return Err("address too long".into());
    }
    if s.chars().any(|c| c.is_uppercase()) {
        return Err("mixed/uppercase address".into());
    }
    let (hrp, rest) = s.rsplit_once('1').ok_or("missing separator")?;
    if hrp.is_empty() || rest.len() < 6 {
        return Err("bad separator/checksum length".into());
    }
    let mut data = Vec::with_capacity(rest.len());
    for c in rest.bytes() {
        let v = CHARSET
            .iter()
            .position(|&x| x == c)
            .ok_or("invalid character")? as u8;
        data.push(v);
    }
    let variant = verify_checksum(hrp, &data).ok_or("checksum mismatch")?;
    let payload = convert_bits(&data[..data.len() - 6], 5, 8, false)
        .ok_or("invalid padding")?;
    Ok((hrp.to_string(), payload, variant))
}

/// Encode (hrp, payload) with the given variant. Used by tests.
pub fn encode(hrp: &str, payload: &[u8], variant: Variant) -> String {
    let data = convert_bits(payload, 8, 5, true).expect("encode");
    let checksum = create_checksum(hrp, &data, variant);
    let mut out = String::with_capacity(hrp.len() + 1 + data.len() + 6);
    out.push_str(hrp);
    out.push('1');
    for &v in data.iter().chain(checksum.iter()) {
        out.push(CHARSET[v as usize] as char);
    }
    out
}
