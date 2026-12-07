//! The wire's bytes are main's: each message spelled out by hand, so a
//! program built against architect `main` and an app built on this crate
//! (or the other way round) read each other.

use architect_process_view::wire::{Adapter, ToGuest, ToHost, Transport, VERSION};
use architect_process_view::{Button, ThemeTokens, ViewInput};

fn u32le(v: u32) -> [u8; 4] {
    v.to_le_bytes()
}

fn string(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&u32le(s.len() as u32));
    out.extend_from_slice(s.as_bytes());
}

#[test]
fn a_hello_is_main_s_bytes() {
    let hello = ToGuest::Hello {
        version: VERSION,
        width: 640,
        height: 480,
        scale: 2.0,
        adapter: Adapter {
            vendor: 0x106b,
            device: 7,
            name: "Apple M2".into(),
        },
        zero_copy: true,
        theme: ThemeTokens::default().with("accent", "#4f7cff"),
    };
    let mut want = vec![1u8];
    want.extend_from_slice(&1u16.to_le_bytes());
    want.extend_from_slice(&u32le(640));
    want.extend_from_slice(&u32le(480));
    want.extend_from_slice(&2.0f32.to_bits().to_le_bytes());
    want.extend_from_slice(&u32le(0x106b));
    want.extend_from_slice(&u32le(7));
    string(&mut want, "Apple M2");
    want.push(1);
    want.extend_from_slice(&u32le(1));
    string(&mut want, "accent");
    string(&mut want, "#4f7cff");
    assert_eq!(VERSION, 1);
    assert_eq!(hello.encode().unwrap(), want);
    assert_eq!(ToGuest::decode(&want).unwrap(), hello);
}

#[test]
fn input_and_frames_are_main_s_bytes() {
    let press = ToGuest::Input {
        seq: 5,
        input: ViewInput::PointerDown {
            x: 1.5,
            y: 2.0,
            button: Button::Secondary,
            mods: vec!["Shift"],
        },
    };
    let mut want = vec![3u8];
    want.extend_from_slice(&5u64.to_le_bytes());
    want.push(0);
    want.extend_from_slice(&1.5f32.to_bits().to_le_bytes());
    want.extend_from_slice(&2.0f32.to_bits().to_le_bytes());
    want.push(1);
    want.push(1);
    string(&mut want, "Shift");
    assert_eq!(press.encode().unwrap(), want);

    let frame = ToHost::Frame {
        buffers: 2,
        slot: 1,
        seq: 9,
        input: 5,
        render_us: 700,
    };
    let mut want = vec![2u8];
    want.extend_from_slice(&2u64.to_le_bytes());
    want.push(1);
    want.extend_from_slice(&9u64.to_le_bytes());
    want.extend_from_slice(&5u64.to_le_bytes());
    want.extend_from_slice(&u32le(700));
    assert_eq!(frame.encode().unwrap(), want);

    let buffers = ToHost::Buffers {
        id: 3,
        transport: Transport::IoSurface,
        width: 8,
        height: 4,
        slots: 3,
        stride: 64,
        offset: 0,
        modifier: 0,
    };
    let mut want = vec![1u8];
    want.extend_from_slice(&3u64.to_le_bytes());
    want.push(2);
    want.extend_from_slice(&u32le(8));
    want.extend_from_slice(&u32le(4));
    want.push(3);
    want.extend_from_slice(&u32le(64));
    want.extend_from_slice(&u32le(0));
    want.extend_from_slice(&0u64.to_le_bytes());
    assert_eq!(buffers.encode().unwrap(), want);
    assert_eq!(ToHost::decode(&want).unwrap(), buffers);

    for (message, tag) in [
        (
            ToGuest::Release {
                buffers: 1,
                slot: 2,
            },
            4u8,
        ),
        (ToGuest::Expose, 5),
        (ToGuest::Theme(ThemeTokens::default()), 6),
        (ToGuest::Tick, 7),
        (
            ToGuest::Resize {
                width: 1,
                height: 1,
                scale: 1.0,
            },
            2,
        ),
    ] {
        let bytes = message.encode().unwrap();
        assert_eq!(bytes[0], tag, "{message:?}");
        assert_eq!(ToGuest::decode(&bytes).unwrap(), message);
    }
}
