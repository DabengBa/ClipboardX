//! Counterexample and property-based regression tests for macOS `NSPasteboard` raw UTF-16
//! `NSData` fallback decoding (`public.utf16-plain-text` and `public.utf16-external-plain-text`).

use cbx_platform_shared::{
    MACOS_PLAIN_TEXT_PASTEBOARD_TYPES, MacosBoundedReadOutcome,
    decode_macos_utf16_pasteboard_bytes, is_macos_utf16_pasteboard_uti,
    macos_utf16_raw_byte_budget, read_first_declared_macos_uti,
};
use proptest::prelude::*;

fn encode_utf16(text: &str, big_endian: bool, with_bom: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() * 2 + 2);
    if with_bom {
        if big_endian {
            out.extend_from_slice(&[0xFE, 0xFF]);
        } else {
            out.extend_from_slice(&[0xFF, 0xFE]);
        }
    }
    for unit in text.encode_utf16() {
        let pair = if big_endian {
            unit.to_be_bytes()
        } else {
            unit.to_le_bytes()
        };
        out.extend_from_slice(&pair);
    }
    out
}

#[test]
fn counterexample_macos_utf16_pasteboard_fallback_honors_bom_apple_endianness_and_budgets() {
    assert!(is_macos_utf16_pasteboard_uti("public.utf16-plain-text"));
    assert!(is_macos_utf16_pasteboard_uti(
        "PUBLIC.UTF16-EXTERNAL-PLAIN-TEXT"
    ));
    assert!(!is_macos_utf16_pasteboard_uti("public.utf8-plain-text"));
    assert!(!is_macos_utf16_pasteboard_uti("public.html"));

    // Raw LE UTF-16 bytes without BOM on `public.utf16-plain-text` (native byte order).
    let sample = "Hello 剪贴板 🚀";
    let le_no_bom = encode_utf16(sample, false, false);
    assert_eq!(
        decode_macos_utf16_pasteboard_bytes("public.utf16-plain-text", &le_no_bom, 1024),
        MacosBoundedReadOutcome::Ready(sample.to_owned())
    );

    // Raw BE UTF-16 bytes without BOM on `public.utf16-external-plain-text` (Apple UTType spec).
    let be_no_bom = encode_utf16(sample, true, false);
    assert_eq!(
        decode_macos_utf16_pasteboard_bytes("public.utf16-external-plain-text", &be_no_bom, 1024),
        MacosBoundedReadOutcome::Ready(sample.to_owned())
    );

    // Explicit BOM overrides default UTI endianness and is stripped from the decoded string.
    let le_with_bom = encode_utf16(sample, false, true);
    assert_eq!(
        decode_macos_utf16_pasteboard_bytes("public.utf16-external-plain-text", &le_with_bom, 1024),
        MacosBoundedReadOutcome::Ready(sample.to_owned())
    );
    let be_with_bom = encode_utf16(sample, true, true);
    assert_eq!(
        decode_macos_utf16_pasteboard_bytes("public.utf16-plain-text", &be_with_bom, 1024),
        MacosBoundedReadOutcome::Ready(sample.to_owned())
    );

    // Empty, lone BOM, and odd-length buffers return `EmptyOrInvalid`.
    assert_eq!(
        decode_macos_utf16_pasteboard_bytes("public.utf16-plain-text", &[], 64),
        MacosBoundedReadOutcome::EmptyOrInvalid
    );
    assert_eq!(
        decode_macos_utf16_pasteboard_bytes("public.utf16-plain-text", &[0xFF, 0xFE], 64),
        MacosBoundedReadOutcome::EmptyOrInvalid
    );
    assert_eq!(
        decode_macos_utf16_pasteboard_bytes("public.utf16-external-plain-text", &[0xFE, 0xFF], 64),
        MacosBoundedReadOutcome::EmptyOrInvalid
    );
    assert_eq!(
        decode_macos_utf16_pasteboard_bytes("public.utf16-plain-text", &[0x41, 0x00, 0x42], 64),
        MacosBoundedReadOutcome::EmptyOrInvalid
    );

    // Oversized UTF-16 payloads return `Oversized` and short-circuit lower-priority alias UTIs.
    let cjk = "你好世界"; // 4 UTF-16 code units = 8 bytes, expands to 12 UTF-8 bytes
    let cjk_le = encode_utf16(cjk, false, false);
    assert_eq!(
        decode_macos_utf16_pasteboard_bytes("public.utf16-plain-text", &cjk_le, 8),
        MacosBoundedReadOutcome::Oversized
    );
    assert_eq!(
        decode_macos_utf16_pasteboard_bytes("public.utf16-plain-text", &cjk_le, 12),
        MacosBoundedReadOutcome::Ready(cjk.to_owned())
    );

    let advertised = vec![
        "public.utf16-plain-text".to_owned(),
        "public.utf16-external-plain-text".to_owned(),
    ];
    let mut visited = Vec::new();
    let outcome =
        read_first_declared_macos_uti(&advertised, MACOS_PLAIN_TEXT_PASTEBOARD_TYPES, |uti| {
            visited.push(uti.to_owned());
            decode_macos_utf16_pasteboard_bytes(uti, &cjk_le, 8)
        });
    assert_eq!(outcome, MacosBoundedReadOutcome::Oversized);
    assert_eq!(visited, vec!["public.utf16-plain-text".to_owned()]);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn property_macos_utf16_decode_roundtrips_unicode_and_enforces_exact_utf8_budget(
        text in "[^\\u{FEFF}]{1,120}",
        external_uti in any::<bool>(),
        with_bom in any::<bool>(),
        bom_big_endian in any::<bool>(),
        budget in 0usize..200,
    ) {
        let uti = if external_uti {
            "public.utf16-external-plain-text"
        } else {
            "public.utf16-plain-text"
        };
        let big_endian = if with_bom { bom_big_endian } else { external_uti };
        let encoded = encode_utf16(&text, big_endian, with_bom);

        // Raw byte budget must never prematurely reject any valid UTF-16 encoding whose decoded
        // UTF-8 length fits within `budget`.
        if text.len() <= budget {
            prop_assert!(
                encoded.len() <= macos_utf16_raw_byte_budget(budget),
                "raw budget {} rejected valid UTF-16 length {} for UTF-8 len {}",
                macos_utf16_raw_byte_budget(budget),
                encoded.len(),
                text.len()
            );
        }

        let outcome = decode_macos_utf16_pasteboard_bytes(uti, &encoded, budget);
        if text.len() <= budget {
            prop_assert_eq!(outcome, MacosBoundedReadOutcome::Ready(text));
        } else {
            prop_assert_eq!(outcome, MacosBoundedReadOutcome::Oversized);
        }
    }
}
