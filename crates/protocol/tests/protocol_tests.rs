//! Tests for IPC message types: wire format, round-trips, and forward
//! compatibility.

use i3neu_protocol::{
    Direction, PROTOCOL_VERSION, RectInfo, Reply, Request, WindowInfo, WorkspaceInfo, decode_reply,
    decode_request, encode_line,
};

fn roundtrip<T>(value: &T) -> T
where
    T: serde::Serialize + serde::de::DeserializeOwned,
{
    let json = serde_json::to_string(value).unwrap();
    serde_json::from_str(&json).unwrap()
}

#[test]
fn requests_roundtrip() {
    let requests = vec![
        Request::Ping,
        Request::GetVersion,
        Request::GetWorkspaces,
        Request::GetWindows { workspace: None },
        Request::GetWindows {
            workspace: Some("1".into()),
        },
        Request::FocusWindow { window_id: 42 },
        Request::MoveWindow {
            window_id: 7,
            direction: Direction::Down,
        },
        Request::ResizeWindow {
            window_id: 7,
            direction: Direction::Left,
            delta: 0.05,
        },
        Request::ReloadConfig,
        Request::GetConfig,
    ];
    for request in &requests {
        assert_eq!(&roundtrip(request), request);
    }
}

#[test]
fn replies_roundtrip() {
    let replies = vec![
        Reply::Pong {
            version: PROTOCOL_VERSION,
        },
        Reply::Version {
            version: PROTOCOL_VERSION,
        },
        Reply::Workspaces {
            workspaces: vec![WorkspaceInfo {
                name: "1".into(),
                focused: true,
                urgent: false,
                window_count: 3,
                rect: RectInfo::new(0, 0, 1920, 1080),
            }],
        },
        Reply::Windows {
            windows: vec![WindowInfo {
                window_id: 1,
                name: "alacritty".into(),
                window_class: "Alacritty".into(),
                workspace: "1".into(),
                focused: true,
                urgent: false,
                floating: false,
                rect: RectInfo::new(10, 20, 300, 400),
            }],
        },
        Reply::Config {
            toml: "[terminal]\ncommand = \"alacritty\"\n".into(),
        },
        Reply::Ok,
        Reply::Error {
            code: "window_not_found".into(),
            message: "Window 99 does not exist.".into(),
        },
    ];
    for reply in &replies {
        assert_eq!(&roundtrip(reply), reply);
    }
}

#[test]
fn wire_format_is_tagged_snake_case() {
    let line = encode_line(&Request::Ping).unwrap();
    assert_eq!(line.trim(), r#"{"type":"ping"}"#);

    let line = encode_line(&Request::ResizeWindow {
        window_id: 3,
        direction: Direction::Up,
        delta: 0.1,
    })
    .unwrap();
    assert!(line.contains(r#""type":"resize_window""#), "{line}");
    assert!(line.contains(r#""direction":"up""#), "{line}");

    let line = encode_line(&Reply::Error {
        code: "boom".into(),
        message: "x".into(),
    })
    .unwrap();
    assert_eq!(
        line.trim(),
        r#"{"type":"error","code":"boom","message":"x"}"#
    );
}

#[test]
fn encode_line_is_newline_terminated() {
    let line = encode_line(&Reply::Ok).unwrap();
    assert!(line.ends_with('\n'));
    assert_eq!(line.lines().count(), 1);
}

#[test]
fn decode_helpers_work() {
    assert_eq!(decode_request(r#"{"type":"ping"}"#).unwrap(), Request::Ping);
    assert_eq!(decode_reply(r#"{"type":"ok"}"#).unwrap(), Reply::Ok);
    assert!(decode_request("not json").is_err());
}

#[test]
fn unknown_fields_are_ignored_for_forward_compatibility() {
    // A newer peer adds fields; an older peer must still parse the message.
    let newer_request = r#"{"type":"get_windows","workspace":null,"future_field":123}"#;
    assert_eq!(
        decode_request(newer_request).unwrap(),
        Request::GetWindows { workspace: None }
    );

    let newer_reply = r#"{"type":"workspaces","workspaces":[],"extra":"hi"}"#;
    assert_eq!(
        decode_reply(newer_reply).unwrap(),
        Reply::Workspaces { workspaces: vec![] }
    );
}

#[test]
fn wrong_type_is_rejected() {
    // A request variant with missing required fields must fail.
    assert!(decode_request(r#"{"type":"focus_window"}"#).is_err());
    // A request type that is not a Reply must fail to decode as a reply.
    assert!(decode_reply(r#"{"type":"ping"}"#).is_err());
}

#[test]
fn protocol_version_is_sane() {
    const {
        assert!(PROTOCOL_VERSION >= 1);
    }
}
