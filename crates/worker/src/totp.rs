use hmac::{Hmac, Mac};
use sha1::Sha1;

type HmacSha1 = Hmac<Sha1>;

const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

pub fn base32_encode(data: &[u8]) -> String {
    let mut out = String::new();
    let mut buffer: u32 = 0;
    let mut bits = 0;
    for &b in data {
        buffer = (buffer << 8) | b as u32;
        bits += 8;
        while bits >= 5 {
            out.push(ALPHABET[((buffer >> (bits - 5)) & 31) as usize] as char);
            bits -= 5;
        }
    }
    if bits > 0 {
        out.push(ALPHABET[((buffer << (5 - bits)) & 31) as usize] as char);
    }
    out
}

pub fn base32_decode(input: &str) -> Option<Vec<u8>> {
    let cleaned: Vec<u8> = input
        .bytes()
        .filter(|b| !b" \t\r\n-=".contains(b))
        .map(|b| b.to_ascii_uppercase())
        .collect();
    let mut out = Vec::new();
    let mut buffer: u32 = 0;
    let mut bits = 0;
    for b in cleaned {
        let val = ALPHABET.iter().position(|&c| c == b)? as u32;
        buffer = (buffer << 5) | val;
        bits += 5;
        if bits >= 8 {
            out.push(((buffer >> (bits - 8)) & 0xff) as u8);
            bits -= 8;
        }
    }
    Some(out)
}

fn hotp(secret: &[u8], counter: u64) -> u32 {
    let Ok(mut mac) = HmacSha1::new_from_slice(secret) else {
        return 0;
    };
    mac.update(&counter.to_be_bytes());
    let result = mac.finalize().into_bytes();
    let offset = (result[19] & 0x0f) as usize;
    let code = ((result[offset] as u32 & 0x7f) << 24)
        | ((result[offset + 1] as u32) << 16)
        | ((result[offset + 2] as u32) << 8)
        | (result[offset + 3] as u32);
    code % 1_000_000
}

pub fn verify_totp(secret_b32: &str, code: &str) -> bool {
    let Some(secret) = base32_decode(secret_b32) else {
        return false;
    };
    let Ok(parsed) = code.trim().parse::<u32>() else {
        return false;
    };
    let now = chrono::Utc::now().timestamp() / 30;
    for offset in -1..=1i64 {
        let counter = (now + offset).max(0) as u64;
        if hotp(&secret, counter) == parsed {
            return true;
        }
    }
    false
}

pub fn generate_secret() -> String {
    let raw = hex::decode(crate::auth::random_hex(20)).unwrap_or_default();
    base32_encode(&raw)
}
