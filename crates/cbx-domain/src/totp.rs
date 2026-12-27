//! Offline RFC 6238 Time-Based One-Time Password (TOTP) generator and Base32 decoder.
//!
//! Computes 6-digit authentication codes and 30-second countdown intervals locally with
//! zero external network or crypto-crate dependencies in `cbx-domain`.

use zeroize::Zeroizing;

const TOTP_STEP_SECS: u64 = 30;
const TOTP_DIGITS_MOD: u32 = 1_000_000;

/// Evaluated 6-digit TOTP token and countdown window for a given UNIX timestamp.
#[derive(Debug, Clone, PartialEq, Eq, zeroize::Zeroize, zeroize::ZeroizeOnDrop)]
pub struct TotpSnapshot {
    /// Raw 6-digit string suitable for clipboard copy or autofill (`"482910"`).
    pub digits: String,
    /// Grouped display format with a space after the third digit (`"482 910"`).
    pub grouped: String,
    /// Remaining validity seconds in the current 30-second window (`1..=30`).
    pub remaining_secs: u8,
}

/// Evaluates an RFC 6238 6-digit TOTP token from a Base32 secret or `otpauth://` URI at `unix_secs`.
///
/// Returns `None` when `raw_secret` is empty or contains no valid Base32 key material.
pub fn evaluate_totp_at(raw_secret: &str, unix_secs: u64) -> Option<TotpSnapshot> {
    let secret_slice = extract_base32_secret(raw_secret)?;
    let key = decode_base32_secret(secret_slice)?;
    if key.is_empty() {
        return None;
    }

    let counter = unix_secs / TOTP_STEP_SECS;
    let remaining_secs = (TOTP_STEP_SECS - (unix_secs % TOTP_STEP_SECS)) as u8;
    let code = hotp_sha1_6(&key, counter);
    let digits = format!("{code:06}");
    let grouped = format!("{} {}", &digits[..3], &digits[3..]);

    Some(TotpSnapshot {
        digits,
        grouped,
        remaining_secs,
    })
}

/// Validates whether `raw_secret` holds a non-empty decodable Base32 key or `otpauth://` URI.
pub fn has_valid_totp_secret(raw_secret: &str) -> bool {
    extract_base32_secret(raw_secret)
        .and_then(decode_base32_secret)
        .is_some_and(|bytes| !bytes.is_empty())
}

fn extract_base32_secret(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed
        .get(..10)
        .is_some_and(|p| p.eq_ignore_ascii_case("otpauth://"))
    {
        let (_, query) = trimmed.split_once('?')?;
        for pair in query.split('&') {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            if k.eq_ignore_ascii_case("secret") && !v.trim().is_empty() {
                return Some(v.trim());
            }
        }
        return None;
    }
    Some(trimmed)
}

fn decode_base32_secret(input: &str) -> Option<Zeroizing<Vec<u8>>> {
    let mut out = Zeroizing::new(Vec::with_capacity((input.len() * 5) / 8 + 1));
    let mut buffer: u32 = 0;
    let mut bits_left: u8 = 0;

    for ch in input.chars() {
        if matches!(ch, ' ' | '-' | '\t' | '=') {
            continue;
        }
        let val: u32 = match ch {
            'A'..='Z' => u32::from(ch as u8 - b'A'),
            'a'..='z' => u32::from(ch as u8 - b'a'),
            '2'..='7' => u32::from(ch as u8 - b'2') + 26,
            _ => return None,
        };
        buffer = (buffer << 5) | val;
        bits_left += 5;
        if bits_left >= 8 {
            bits_left -= 8;
            out.push(((buffer >> bits_left) & 0xFF) as u8);
        }
    }

    if out.is_empty() { None } else { Some(out) }
}

fn hotp_sha1_6(key: &[u8], counter: u64) -> u32 {
    let mac = hmac_sha1(key, &counter.to_be_bytes());
    let offset = usize::from(mac[19] & 0x0F);
    let binary = ((u32::from(mac[offset] & 0x7F)) << 24)
        | (u32::from(mac[offset + 1]) << 16)
        | (u32::from(mac[offset + 2]) << 8)
        | u32::from(mac[offset + 3]);
    binary % TOTP_DIGITS_MOD
}

fn hmac_sha1(key: &[u8], message: &[u8]) -> Zeroizing<[u8; 20]> {
    let mut key_block = Zeroizing::new([0u8; 64]);
    if key.len() > 64 {
        let hashed = sha1_digest(key);
        key_block[..20].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = Zeroizing::new([0x36u8; 64]);
    let mut opad = Zeroizing::new([0x5Cu8; 64]);
    for i in 0..64 {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner_input = Zeroizing::new(Vec::with_capacity(64 + message.len()));
    inner_input.extend_from_slice(&*ipad);
    inner_input.extend_from_slice(message);
    let inner_hash = Zeroizing::new(sha1_digest(&inner_input));

    let mut outer_input = Zeroizing::new([0u8; 84]);
    outer_input[..64].copy_from_slice(&*opad);
    outer_input[64..].copy_from_slice(&*inner_hash);
    Zeroizing::new(sha1_digest(&*outer_input))
}

fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0x00);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let (blocks, _) = padded.as_chunks::<64>();
    for block in blocks {
        let mut w = [0u32; 80];
        let (words, _) = block.as_chunks::<4>();
        for (idx, word) in words.iter().enumerate() {
            w[idx] = u32::from_be_bytes(*word);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let mut a = h0;
        let mut b = h1;
        let mut c = h2;
        let mut d = h3;
        let mut e = h4;

        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6238_sha1_test_vectors_and_otpauth_uri_roundtrip() {
        // RFC 6238 standard ASCII seed "12345678901234567890" encoded in Base32:
        let seed_b32 = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";

        // 59s -> 94287082 % 1_000_000 = 287082, remaining 1s
        let snap_59 = evaluate_totp_at(seed_b32, 59);
        assert_eq!(
            snap_59,
            Some(TotpSnapshot {
                digits: "287082".to_owned(),
                grouped: "287 082".to_owned(),
                remaining_secs: 1,
            })
        );

        // 1111111109s (1111111080 + 29) -> 07081804 % 1_000_000 = 081804, remaining 1s
        let snap_mid = evaluate_totp_at("gezd-gnbv gy3t-qojq gezd gnbv gy3t qojq", 1_111_111_109);
        assert_eq!(
            snap_mid,
            Some(TotpSnapshot {
                digits: "081804".to_owned(),
                grouped: "081 804".to_owned(),
                remaining_secs: 1,
            })
        );
        let snap_20 = evaluate_totp_at(seed_b32, 1_111_111_090);
        assert_eq!(snap_20.map(|s| s.remaining_secs), Some(20));

        let uri = format!("otpauth://totp/GitHub:dev@example.com?secret={seed_b32}&issuer=GitHub");
        assert!(has_valid_totp_secret(&uri));
        assert_eq!(
            evaluate_totp_at(&uri, 1_234_567_890).map(|mut s| std::mem::take(&mut s.digits)),
            Some("005924".to_owned())
        );

        assert!(!has_valid_totp_secret(""));
        assert!(!has_valid_totp_secret("not-valid-base32!@#"));
        assert!(evaluate_totp_at("   ", 100).is_none());
    }
}
