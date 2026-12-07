//! The guest's ring over shared memory, with no GPU: a program on a
//! thread of the test renders on the CPU, and the test is the app,
//! speaking the wire by hand.

use std::os::fd::OwnedFd;
use std::time::{Duration, Instant};

use architect_process_view::guest::{self, Event, Fallback, GuestError, Ring};
use architect_process_view::shm::Shared;
use architect_process_view::sock::Socket;
use architect_process_view::wire::{self, Adapter, ToGuest, ToHost, Transport};
use architect_process_view::{ThemeTokens, ViewInput};

/// A frame's pixels: `x`, `y`, the frame's number, opaque.
fn pattern((width, height): (u32, u32), seq: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            out.extend_from_slice(&[x as u8, y as u8, seq as u8, 255]);
        }
    }
    out
}

/// The program: a frame whenever the app can take one, until it closes
/// the view. What it saw, for the test to check.
fn program(socket: Socket) -> Result<Vec<Event>, GuestError> {
    let mut seen = Vec::new();
    match serve(socket, &mut seen) {
        // The app closed the view with a frame on its way.
        Err(e) if e.is_closed() => Ok(seen),
        served => served.map(|()| seen),
    }
}

fn serve(socket: Socket, seen: &mut Vec<Event>) -> Result<(), GuestError> {
    let hello = guest::wait_for_hello(&socket)?;
    let mut ring = Ring::cpu(socket, &hello, guest::DEFAULT_SLOTS)?;
    assert_eq!(ring.fallback(), Some(&Fallback::Cpu));
    assert_eq!(ring.transport(), Transport::Shm);
    let mut seq = 0;
    loop {
        let timeout = ring.ready().then_some(Duration::ZERO);
        match ring.wait(timeout)? {
            Some(Event::Closed) => return Ok(()),
            Some(event) => seen.push(event),
            None => {}
        }
        if ring.ready() {
            seq += 1;
            let presented = ring
                .present_pixels(&pattern(ring.size(), seq), Instant::now())?
                .expect("ready: sent");
            assert_eq!(presented.seq, seq);
            assert!(
                ring.present_pixels(&pattern(ring.size(), seq), Instant::now())?
                    .is_none(),
                "no credit until the app ticks"
            );
        }
    }
}

fn recv(socket: &Socket) -> (ToHost, Vec<OwnedFd>) {
    assert!(
        socket.wait(Some(Duration::from_secs(10))).unwrap(),
        "no message within 10 s"
    );
    let (bytes, fds) = socket.recv().unwrap().expect("the program closed");
    (ToHost::decode(&bytes).unwrap(), fds)
}

fn send(socket: &Socket, message: &ToGuest) {
    socket.send(&message.encode().unwrap(), &[]).unwrap();
}

/// The newest buffers' mapping and their frame, checked against the
/// pattern; the slot released and the next frame asked for.
fn frame(socket: &Socket, map: &Shared, (width, height): (u32, u32), buffers: u64) -> (u64, u64) {
    let (message, _) = recv(socket);
    let ToHost::Frame {
        buffers: got,
        slot,
        seq,
        input,
        ..
    } = message
    else {
        panic!("a frame, got {message:?}");
    };
    assert_eq!(got, buffers);
    let len = (width * height * 4) as usize;
    // SAFETY: the program writes a slot only once it is released, below.
    let pixels = unsafe { map.bytes(len * usize::from(slot), len) }.unwrap();
    assert_eq!(pixels, pattern((width, height), seq), "frame {seq}");
    send(socket, &ToGuest::Release { buffers, slot });
    send(socket, &ToGuest::Tick);
    (seq, input)
}

fn buffers(socket: &Socket) -> (u64, (u32, u32), Shared) {
    let (message, fds) = recv(socket);
    let ToHost::Buffers {
        id,
        transport,
        width,
        height,
        slots,
        stride,
        ..
    } = message
    else {
        panic!("buffers, got {message:?}");
    };
    assert_eq!(transport, Transport::Shm);
    assert_eq!(slots, guest::DEFAULT_SLOTS);
    assert_eq!(stride, width * 4);
    assert_eq!(fds.len(), 1);
    let len = (stride * height) as usize * usize::from(slots);
    let map = Shared::map(fds.into_iter().next().unwrap(), len, false).unwrap();
    (id, (width, height), map)
}

#[test]
fn a_cpu_ring_serves_frames_resizes_and_shows_input() {
    let (host, guest_end) = Socket::pair().unwrap();
    let program = std::thread::spawn(move || program(Socket::from_fd(guest_end)));
    send(
        &host,
        &ToGuest::Hello {
            version: wire::VERSION,
            width: 32,
            height: 8,
            scale: 1.0,
            adapter: Adapter::default(),
            zero_copy: true,
            theme: ThemeTokens::default(),
        },
    );
    let (id, size, map) = buffers(&host);
    assert_eq!((id, size), (1, (32, 8)));
    let (first, _) = frame(&host, &map, size, id);
    let (second, _) = frame(&host, &map, size, id);
    assert!(second > first);

    // A new size: new buffers, and frames of them.
    send(
        &host,
        &ToGuest::Resize {
            width: 16,
            height: 12,
            scale: 2.0,
        },
    );
    // The frame in flight was of the old buffers; read to the new ones.
    let (id, size, map) = loop {
        let (message, fds) = recv(&host);
        if let ToHost::Buffers { .. } = message {
            assert_eq!(fds.len(), 1);
            let ToHost::Buffers {
                id,
                width,
                height,
                stride,
                slots,
                ..
            } = message
            else {
                unreachable!()
            };
            let len = (stride * height) as usize * usize::from(slots);
            let map = Shared::map(fds.into_iter().next().unwrap(), len, false).unwrap();
            break (id, (width, height), map);
        }
    };
    assert_eq!((id, size), (2, (16, 12)));
    frame(&host, &map, size, id);

    // Input: a frame says it shows it.
    send(
        &host,
        &ToGuest::Input {
            seq: 7,
            input: ViewInput::Focus(true),
        },
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while frame(&host, &map, size, id).1 != 7 {
        assert!(Instant::now() < deadline, "no frame showing input 7");
    }
    send(
        &host,
        &ToGuest::Theme(ThemeTokens::default().with("a", "b")),
    );
    frame(&host, &map, size, id);

    drop(host);
    let seen = program.join().unwrap().unwrap();
    assert!(seen.contains(&Event::Resized {
        width: 16,
        height: 12,
        scale: 2.0
    }));
    assert!(seen.contains(&Event::Input {
        seq: 7,
        input: ViewInput::Focus(true)
    }));
    assert!(seen.contains(&Event::Theme(ThemeTokens::default().with("a", "b"))));
}

#[test]
fn a_ring_refuses_what_it_cannot_send() {
    let (host, guest_end) = Socket::pair().unwrap();
    let hello = guest::Hello {
        width: 4,
        height: 4,
        scale: 1.0,
        adapter: Adapter::default(),
        zero_copy: false,
        theme: ThemeTokens::default(),
    };
    assert!(matches!(
        Ring::cpu(Socket::from_fd(guest_end), &hello, 0),
        Err(GuestError::Slots(0))
    ));
    let (_host2, guest_end) = Socket::pair().unwrap();
    let mut ring = Ring::cpu(Socket::from_fd(guest_end), &hello, 2).unwrap();
    assert!(matches!(
        ring.present_pixels(&[0; 3], Instant::now()),
        Err(GuestError::Pixels {
            got: 3,
            want: 64,
            ..
        })
    ));
    drop(host);
}

/// A program the app never says hello to: an error once it closes, not
/// a hang; and another protocol version is refused.
#[test]
fn no_hello_or_another_version_is_an_error() {
    let (host, guest_end) = Socket::pair().unwrap();
    let guest = Socket::from_fd(guest_end);
    send(&host, &ToGuest::Tick);
    drop(host);
    assert!(matches!(
        guest::wait_for_hello(&guest),
        Err(GuestError::NoHello)
    ));

    let (host, guest_end) = Socket::pair().unwrap();
    let guest = Socket::from_fd(guest_end);
    send(
        &host,
        &ToGuest::Hello {
            version: 99,
            width: 1,
            height: 1,
            scale: 1.0,
            adapter: Adapter::default(),
            zero_copy: false,
            theme: ThemeTokens::default(),
        },
    );
    assert!(matches!(
        guest::wait_for_hello(&guest),
        Err(GuestError::Version(99))
    ));
}
