use super::*;

#[test]
fn rejects_unsafe_and_aliased_names() -> Result<(), OcrError> {
    for path in [
        "../a",
        "/a",
        r"C:\a",
        r"\\share\file",
        r"a\..\b",
        "x:y",
        "CON",
        "NUL.txt",
        "Lpt².log",
        "COM1 .exe",
        "a./b",
        "a /b",
        "foo\0x",
        "foo\n",
        ".",
        "./",
    ] {
        assert!(
            normalized_archive_relative_components(path).is_err(),
            "{path:?}"
        );
    }
    let mut manifest = Manifest::default();
    manifest.check("a/b", false, 0, 3, 4)?;
    assert!(manifest.check(r"A\B", false, 0, 1, 4).is_err());
    assert!(manifest.check("c", false, 0, 2, 4).is_err());
    Ok(())
}

#[test]
fn actual_output_never_crosses_either_budget() -> Result<(), OcrError> {
    let cancel = OcrCancellation::default();
    let mut output = Vec::new();
    let mut remaining = 4;
    copy_exact(&mut &b"ok"[..], &mut output, 2, &mut remaining, &cancel)?;
    for (bytes, declared) in [(&b"abc"[..], 3), (&b"ab"[..], 1)] {
        assert!(
            copy_exact(
                &mut &bytes[..],
                &mut output,
                declared,
                &mut remaining,
                &cancel
            )
            .is_err()
        );
        assert_eq!(output, b"ok");
        assert_eq!(remaining, 2);
    }
    assert!(copy_exact(&mut &b""[..], &mut output, 1, &mut remaining, &cancel).is_err());
    cancel.cancel();
    assert!(copy_exact(&mut &b"x"[..], &mut output, 1, &mut remaining, &cancel).is_err());
    Ok(())
}

#[test]
fn official_filters_and_dictionary_boundaries() -> Result<(), OcrError> {
    assert_eq!(dictionary_bytes(&[0x21], &[24])?, 16 * 1024 * 1024);
    assert_eq!(dictionary_bytes(&[3, 3, 1, 3], &[])?, 0);
    assert_eq!(dictionary_bytes(&[0x21], &[26])?, MAX_DICTIONARY);
    assert!(dictionary_bytes(&[0x21], &[27])? > MAX_DICTIONARY);
    assert!(dictionary_bytes(&[0x21], &[40]).is_err());
    assert!(dictionary_bytes(&[3, 1, 1], &[93, 0, 0, 0, 128])? > MAX_DICTIONARY);
    assert!(dictionary_bytes(&[0x06, 0xf1, 7, 1], &[]).is_err());
    Ok(())
}
