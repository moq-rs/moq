//! The bytes here come from the RFCs, or were written by the crate `web-transport-proto` 0.8.1.
//! So they show a mistake that our two directions have in common.

use crate::transport::web_transport::messages::{
    HeaderError, PROTOCOL, PROTOCOLS, PeerSettings, Request, Response, close_session,
    control_stream, from_http3, is_reserved, read_close_session, to_http3,
};
use crate::transport::web_transport::{qpack, varint};

const NEW: PeerSettings = PeerSettings {
    has_web_transport: true,
    is_new: true,
};
const OLD: PeerSettings = PeerSettings {
    has_web_transport: true,
    is_new: false,
};

/// The content of the only frame.
fn content(mut frame: &[u8]) -> &[u8] {
    varint::read(&mut frame).unwrap();
    let length = varint::read(&mut frame).unwrap();
    assert_eq!(frame.len() as u64, length);
    frame
}

/// All settings of a frame, with the smallest one first.
fn settings(mut content: &[u8]) -> Vec<(u64, u64)> {
    let mut settings = Vec::new();
    while !content.is_empty() {
        let id = varint::read(&mut content).unwrap();
        settings.push((id, varint::read(&mut content).unwrap()));
    }
    settings.sort_unstable();
    settings
}

fn encoded(settings: &[(u64, u64)]) -> Vec<u8> {
    let mut content = Vec::new();
    for (id, value) in settings {
        varint::write(&mut content, *id);
        varint::write(&mut content, *value);
    }
    content
}

fn request(protocols: &[&str]) -> Request {
    Request {
        authority: "relay.test:4433".to_owned(),
        path: "/x?y".to_owned(),
        protocols: protocols.iter().map(ToString::to_string).collect(),
    }
}

// --- Settings

#[test]
fn our_settings() {
    let theirs = b"\x00\x04\x2b\xac\x7c\xf0\x00\x01\x80\xff\xd2\x77\x01\x08\x01\x33\x01\
        \xab\x60\x37\x42\x01\xc0\x00\x00\x00\xc6\x71\x70\x6a\x01\xab\x60\x37\x43\x01\
        \x94\xe9\xcd\x29\x01\x06\x80\x00\x40\x00";
    let ours = control_stream();
    assert_eq!(ours[..3], theirs[..3]);
    // Their order has no meaning.
    assert_eq!(settings(content(&ours[1..])), settings(&theirs[3..]));
    assert_eq!(PeerSettings::decode(content(&ours[1..])), Ok(NEW));
}

#[test]
fn settings_of_each_draft() {
    let none = PeerSettings {
        has_web_transport: false,
        is_new: false,
    };
    // Those of Chrome 114, with one that means nothing.
    let chrome = [
        (1, 65536),
        (6, 16384),
        (7, 100),
        (0x33, 1),
        (0xff_d277, 1),
        (0x2b60_3742, 1),
        (0x1_08fa_a1a1, 454_654_587),
    ];
    for (settings, expected) in [
        (&chrome[..], OLD),
        (&[(0x33, 1), (0x2c7c_f000, 1)], NEW),
        (&[(0x33, 1), (0x14e9_cd29, 5)], OLD),
        (&[(0xff_d277, 1), (0xc671_706a, 5)], OLD),
        (&[(0x33, 1), (0x2b60_3742, 1), (0x2b60_3743, 1)], OLD),
        // It has it, but wants none.
        (&[(0x33, 1), (0x14e9_cd29, 0)], none),
        (&[(0x33, 1), (0x2b60_3742, 1), (0x2b60_3743, 0)], none),
        // Without datagrams, there is no WebTransport.
        (
            &[(0x2c7c_f000, 1)],
            PeerSettings {
                is_new: true,
                ..none
            },
        ),
        (&[(0x33, 0), (0xff_d277, 1), (0x14e9_cd29, 1)], none),
        (&[(0x33, 1)], none),
        (&[], none),
    ] {
        assert_eq!(PeerSettings::decode(&encoded(settings)), Ok(expected));
    }
}

#[test]
fn settings_that_are_wrong() {
    for content in [
        encoded(&[(0x33, 2)]),
        encoded(&[(0x08, 2)]),
        encoded(&[(0x2c7c_f000, 2)]),
        encoded(&[(0x33, 1), (0x06, 1), (0x33, 1)]),
        encoded(&[(0x03, 1)]),
        b"\x33".to_vec(),
        b"\x33\x40".to_vec(),
    ] {
        assert!(PeerSettings::decode(&content).is_err(), "{content:x?}");
    }
}

// --- Headers

#[test]
fn a_request() {
    let start = b"\x00\x00\xcf\xd7\x50\x0frelay.test:4433\x51\x04/x?y\x27\x02:protocol";
    let available = b"\x27\x0fwt-available-protocols";
    for (protocols, end) in [
        (
            &["moqt-22", "moqt-18"][..],
            &b"\x14\"moqt-22\", \"moqt-18\""[..],
        ),
        (&["a\"b\\c"], b"\x09\"a\\\"b\\\\c\""),
        (&[], b""),
    ] {
        let available = if end.is_empty() { &b""[..] } else { available };
        for (settings, protocol) in [
            (OLD, &b"\x0cwebtransport"[..]),
            (NEW, b"\x0fwebtransport-h3"),
        ] {
            let bytes = [&start[..], protocol, available, end].concat();
            let request = request(protocols);
            let frame = request.encode(settings);
            assert_eq!(content(&frame), bytes);
            assert_eq!(frame[0], 1);
            assert_eq!(Request::decode(&bytes), Ok(request));
        }
    }
}

#[test]
fn an_answer() {
    let draft = b"\x27\x15sec-webtransport-http3-draft\x07draft02";
    for (status, protocol, start, end) in [
        (
            200,
            Some("moqt-22"),
            &b"\x00\x00\xd9"[..],
            &b"\x27\x04wt-protocol\x09\"moqt-22\""[..],
        ),
        (400, None, b"\x00\x00\xff\x04", b""),
        (429, None, b"\x00\x00\x5f\x09\x03429", b""),
    ] {
        let bytes = [start, draft, end].concat();
        let response = Response {
            status,
            protocol: protocol.map(str::to_owned),
        };
        assert_eq!(content(&response.encode()), bytes);
        assert_eq!(Response::decode(&bytes), Ok(response));
    }
}

const REQUEST: [(&str, &str); 5] = [
    (":method", "CONNECT"),
    (":scheme", "https"),
    (":authority", "a.test"),
    (":path", "/"),
    (":protocol", "webtransport"),
];

#[test]
fn requests_that_are_wrong() {
    let decode = |fields: &[(&str, &str)]| Request::decode(&qpack::encode(fields));
    assert!(decode(&REQUEST).is_ok());
    for (index, value) in [
        (0, "GET"),
        (1, "http"),
        (2, ""),
        (2, "a@b.test"),
        (2, "a.test/x"),
        (3, ""),
        (3, "x"),
        (3, "/a b"),
        (3, "/a#b"),
        (3, "/\u{e9}"),
        (4, "websocket"),
    ] {
        let mut fields = REQUEST;
        fields[index].1 = value;
        assert!(decode(&fields).is_err(), "{fields:?}");
    }
    for index in 0..REQUEST.len() {
        let mut fields = REQUEST.to_vec();
        let field = fields.remove(index);
        assert!(decode(&fields).is_err(), "without {field:?}");
        // Twice, or behind a header without a colon.
        assert!(decode(&[&REQUEST[..], &[field]].concat()).is_err());
        assert!(decode(&[&fields[..], &[("a", "b"), field]].concat()).is_err());
    }
    for field in [
        (":status", "200"),
        ("Upper", "x"),
        ("a b", "x"),
        ("", "x"),
        ("connection", "x"),
        ("a", "x\r\ny"),
        ("a", "\0"),
    ] {
        assert!(decode(&[&REQUEST[..], &[field]].concat()).is_err());
    }
    // A browser does not escape these.
    let mut fields = REQUEST;
    fields[3].1 = "/a?b={c|d}";
    assert_eq!(decode(&fields).unwrap().path, "/a?b={c|d}");
    // Any other header does no harm, even if its value is no UTF-8.
    let mut bytes = qpack::encode(&REQUEST);
    bytes.extend_from_slice(b"\x21x\x02\xff\xfe");
    assert!(Request::decode(&bytes).is_ok());
    let dynamic = HeaderError::Compression(qpack::Error::Dynamic);
    assert_eq!(Request::decode(b"\x00\x00\x80"), Err(dynamic));
}

#[test]
fn answers_that_are_wrong() {
    for fields in [
        &[][..],
        &[(":status", "")],
        &[(":status", "20")],
        &[(":status", "+20")],
        &[(":status", "200"), (":status", "200")],
        &[(":status", "200"), (":path", "/")],
        &[("a", "b"), (":status", "200")],
    ] {
        let result = Response::decode(&qpack::encode(fields));
        assert!(
            matches!(result, Err(HeaderError::Malformed(_))),
            "{fields:?}"
        );
    }
}

/// RFC 9651, 3.1 and 3.3.3. A list may have several headers, and an answer has one string.
#[test]
fn protocols() {
    let offered = |values: &[&str]| {
        let values = values.iter().map(|value| (PROTOCOLS, *value));
        let fields: Vec<_> = REQUEST.into_iter().chain(values).collect();
        Request::decode(&qpack::encode(&fields)).unwrap().protocols
    };
    assert_eq!(offered(&["\"a\"", "\"b\",\t \"c\" "]), ["a", "b", "c"]);
    assert_eq!(offered(&["\"a\";q=1;x, \"b\";y=\",\\\"\""]), ["a", "b"]);
    assert_eq!(offered(&["\"a,b\""]), ["a,b"]);
    let nothing: [&str; 0] = [];
    for wrong in [
        "a",
        "\"a\", b",
        "\"a\",",
        "\"a",
        "\"a\\",
        "\"\\a\"",
        "\"a\" \"b\"",
        "1",
        "(\"a\")",
        "",
    ] {
        assert_eq!(offered(&[wrong]), nothing, "{wrong}");
    }

    let chosen = |values: &[&str]| {
        let values = values.iter().map(|value| (PROTOCOL, *value));
        let fields: Vec<_> = [(":status", "200")].into_iter().chain(values).collect();
        let response = Response::decode(&qpack::encode(&fields)).unwrap();
        response.protocol
    };
    assert_eq!(chosen(&["\"a\";x"]).as_deref(), Some("a"));
    for wrong in [&["a"][..], &["\"a\", \"b\""], &["\"a\"", "\"a\""], &[""]] {
        assert_eq!(chosen(wrong), None, "{wrong:?}");
    }
}

// --- The end, and codes

#[test]
fn the_end_of_a_session() {
    let capsule = b"\x68\x43\x0a\x00\x00\x00\x03enough";
    let frame = close_session(3, "enough");
    assert_eq!(content(&frame), capsule);
    assert_eq!(read_close_session(&capsule[3..]), Some((3, "enough")));
    assert_eq!(read_close_session(b"\x00\x00\x00\x00"), Some((0, "")));
    assert_eq!(read_close_session(b"\x00\x00\x00"), None);
    assert_eq!(read_close_session(b"\x00\x00\x00\x00\xff"), None);
}

#[test]
fn codes_there_and_back() {
    for (code, http3) in [
        (0, 0x52e4_a40f_a8db),
        (30, 0x52e4_a40f_a8fa),
        (u32::MAX, 0x52e5_ac98_3162),
    ] {
        assert_eq!(to_http3(code), http3);
        assert_eq!(from_http3(http3), Some(code));
    }
    for code in (0..5000).chain(u32::MAX - 5000..=u32::MAX) {
        assert!(!is_reserved(to_http3(code)));
        assert_eq!(from_http3(to_http3(code)), Some(code));
    }
    // Before and behind them, and one that is left out.
    for http3 in [
        0,
        0x100,
        0x52e4_a40f_a8da,
        0x52e4_a40f_a8f9,
        0x52e5_ac98_3163,
    ] {
        assert_eq!(from_http3(http3), None, "{http3:#x}");
    }
}
