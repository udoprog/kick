use super::*;

#[test]
fn test_redact() {
    let mut owned = RString::new();
    owned.push_rstr("this is a password: ");
    owned.push_redacted("hunter2");
    owned.push_rstr("... now the secret is out!");

    assert_eq!(
        format!("See {owned}"),
        "See this is a password: ***... now the secret is out!"
    );

    assert_eq!(
        owned.to_exposed(),
        "this is a password: hunter2... now the secret is out!"
    );
}

#[test]
fn secrets_are_redacted_wherever_they_occur() {
    let mut secrets = Secrets::default();

    for secret in ["", "hunter2", "hunter", "ter2go", "aa", "sn\u{f6}", "a\nb"] {
        secrets.insert(secret);
    }

    for (value, expected) in [
        ("", ""),
        ("nothing", "nothing"),
        ("hunter2", "***"),
        ("a hunter2, hunter3\nand hunter2", "a ***, ***3\nand ***"),
        ("\u{f6}hunter2\u{f6}", "\u{f6}***\u{f6}"),
        ("hunter2go hunter2 go", "*** *** go"),
        ("baaab", "b***b"),
        ("sn\u{f6}", "sn\u{f6}"),
    ] {
        let redacted = secrets.redact(value);
        assert_eq!(redacted.to_string(), expected);
        assert_eq!(redacted.to_exposed(), value);
    }
}

fn secrets(secrets: &[&str]) -> Secrets {
    let mut out = Secrets::default();

    for secret in secrets {
        out.insert(secret);
    }

    out
}

#[test]
fn hidden_secrets_leave_everything_else_alone() {
    let secrets = secrets(&["hunter2", "hunter", "ter2go", "aa", "sn\u{f6}", " "]);

    for (value, expected) in [
        (&b""[..], &b""[..]),
        (b"nothing\r\n", b"nothing\r\n"),
        (b"a hunter2, hunter3\nand hunter2", b"a ***, ***3\nand ***"),
        (b"hunter2go hunter2 go", b"*** *** go"),
        (b"hunter2hunter2", b"******"),
        (b"baaab", b"b***b"),
        (b"sn\xc3\xb6 sn\xc3 sn", b"*** sn\xc3 sn"),
        (b"\xff\0hunter2\xfe", b"\xff\0***\xfe"),
        (b"\x1b[31mhunter2\x1b[0m\n", b"\x1b[31m***\x1b[0m\n"),
    ] {
        assert_eq!(secrets.hide_bytes(value), expected, "{value:?}");
    }

    assert!(matches!(secrets.hide("nothing"), Cow::Borrowed("nothing")));
    assert_eq!(secrets.hide("a hunter2"), "a ***");
    assert_eq!(Secrets::default().hide("hunter2"), "hunter2");
}

#[test]
fn secrets_are_added_to_those_which_are_known() {
    let mut both = secrets(&["hunter2"]);
    both.extend(&secrets(&["hunter2", "hunter3"]));
    assert_eq!(both.hide("hunter2 hunter3"), "*** ***");
    assert_eq!(both.redact("hunter3").to_string(), "***");
}

#[test]
fn every_line_of_a_secret_is_hidden() {
    let secrets = secrets(&["{\n  \"key\": \"hunter2\",\r\n\n  abc\n}\n"]);

    for (value, expected) in [
        ("{\n  \"key\": \"hunter2\",\r\n\n  abc\n}\n", "***\n"),
        ("> \"key\": \"hunter2\",\n> abc\n> }", "> ***\n> abc\n> }"),
        (r#"{"a": "\"key\": \"hunter2\","}"#, r#"{"a": "***"}"#),
        (
            r#"["{\n  \"key\": \"hunter2\",\r\n\n  abc\n}\n"]"#,
            r#"["***\n"]"#,
        ),
    ] {
        assert_eq!(secrets.hide(value), expected);
    }
}

#[test]
fn short_secrets_are_hidden_if_they_are_all_there_is() {
    assert_eq!(secrets(&["abc\n"]).hide("abcd"), "***d");
}

#[test]
fn escaped_secrets_are_hidden() {
    let secrets = secrets(&["a\"b\\c\u{7}"]);
    assert_eq!(secrets.hide("a\"b\\c\u{7}"), "***");
    assert_eq!(secrets.hide(r#""a\"b\\c\u0007""#), r#""***""#);
}

#[test]
fn secrets_are_hidden_however_they_are_split() {
    let secrets = secrets(&["hunter2", "hunter", "ter2go", "aa", "one line\nand two"]);

    let value = b"a hunter2go, hunter3 aaa \xffhunt one line\nand one line\nand two hunter2";
    let expected = b"a ***, ***3 *** \xffhunt ***\nand *** ***";
    assert_eq!(secrets.hide_bytes(value), expected);

    for (at, _) in value.iter().enumerate() {
        let (first, second) = value.split_at(at);
        let mut redactor = secrets.redactor();
        let mut out = redactor.push(first);
        out.extend(redactor.push(second));
        out.extend(redactor.finish());
        assert_eq!(out, expected, "split at {at}");
    }

    for len in 1..8 {
        let mut redactor = secrets.redactor();
        let mut out = Vec::new();

        for piece in value.chunks(len) {
            out.extend(redactor.push(piece));
        }

        out.extend(redactor.finish());
        assert_eq!(out, expected, "in pieces of {len}");
    }
}

#[test]
fn only_what_could_be_a_secret_is_held_back() {
    let mut redactor = secrets(&["hunter2", "hunter2go"]).redactor();

    for (piece, expected) in [
        ("Password: ", "Password: "),
        ("a hu", "a "),
        ("n", ""),
        ("d", "hund"),
        ("hhunt", "h"),
        ("er2", "***"),
        ("g", ""),
        ("!", "g!"),
        ("hunt", ""),
    ] {
        assert_eq!(redactor.push(piece.as_bytes()), expected.as_bytes());
    }

    assert_eq!(redactor.finish(), b"hunt");
    assert_eq!(redactor.finish(), b"");
}

#[test]
fn test_eq() {
    let mut a = RString::new();
    let mut b = RString::new();

    a.push_rstr("prefix");
    assert!(a.push_redacted("foo"));
    assert!(a.push_redacted("bar"));
    a.push_rstr("suffix");

    b.push_rstr("prefix");
    assert!(b.push_redacted("fo"));
    assert!(b.push_redacted("obar"));
    b.push_rstr("suffix");

    assert_eq!(a, b);
    assert_eq!(b, a);
    assert!(a.exposed_eq(&b));
    assert!(b.exposed_eq(&a));

    assert!(a.str_eq("prefixfoobarsuffix"));
    assert!(b.str_eq("prefixfoobarsuffix"));
}

#[test]
fn test_push_redacted_invalid_leaves_string_unmodified() {
    let mut s = RString::new();
    s.push_rstr("prefix");

    assert!(!s.push_redacted("ok\u{7}"));
    assert!(!s.push_redacted("snowman \u{2603}"));
    assert!(!s.push_redacted("tab\there"));

    assert_eq!(s.as_raw(), "prefix");
    assert_eq!(s.to_exposed(), "prefix");
    assert!(RString::redacted("bad\n").is_none());
    assert!(RString::redacted("good").is_some());
}

#[test]
fn test_redacted_roundtrip_printable_ascii() {
    let all = (0x20u8..0x7f).map(char::from).collect::<String>();
    let s = RString::redacted(&all).unwrap();
    assert_eq!(s.to_exposed(), all);
    assert_eq!(s.to_string(), "***");
}

#[test]
fn test_arbitrary_tag_input_decodes_safely() {
    // A tag start marker followed by ordinary text was not produced by
    // `push_redacted`, so the redacted span decodes to replacement chars
    // instead of underflowing.
    let s = RStr::new("a\u{E0001}bc");
    assert_eq!(s.to_exposed(), "a\u{FFFD}\u{FFFD}");
    assert_eq!(s.to_string(), "a***");

    // Same with an explicit end marker and trailing public text.
    let s = RStr::new("a\u{E0001}x\u{E007F}y");
    assert_eq!(s.to_exposed(), "a\u{FFFD}y");

    // Tag-range characters outside of printable ASCII and unpaired markers.
    let s = RString::from(String::from(
        "\u{E0001}\u{E0000}\u{E0005}\u{E0041}\u{E007F}",
    ));
    assert_eq!(s.to_exposed(), "\u{FFFD}\u{FFFD}A");

    let s = RStr::new("\u{E0001}");
    assert_eq!(s.to_exposed(), "");
    let s = RStr::new("\u{E0001}\u{E0001}");
    assert_eq!(s.to_exposed(), "\u{FFFD}");

    assert!(!RStr::new("\u{E0001}abc").str_eq("abc"));
}
