//! The socket pair with descriptors beside its messages, and the shared
//! memory those descriptors map.

use std::os::fd::AsFd as _;
use std::time::Duration;

use architect_process_view::shm::Shared;
use architect_process_view::sock::Socket;

/// A message with a shared-memory file beside it: the other end maps the
/// same bytes, and the end closing reads as the end.
#[test]
fn shared_memory_travels_beside_a_message() {
    let (host, guest) = Socket::pair().unwrap();
    let guest = Socket::from_fd(guest);
    let made = Shared::create(4096).unwrap();
    // SAFETY: nothing else reads these bytes now.
    unsafe { made.bytes_mut(100, 6) }
        .unwrap()
        .copy_from_slice(b"pixels");
    guest.send(b"buffers", &[made.as_fd()]).unwrap();
    guest.send(b"frame", &[]).unwrap();

    assert!(host.wait(Some(Duration::from_secs(5))).unwrap());
    let (bytes, fds) = host.recv().unwrap().unwrap();
    assert_eq!((bytes.as_slice(), fds.len()), (&b"buffers"[..], 1));
    let mapped = Shared::map(fds.into_iter().next().unwrap(), 4096, false).unwrap();
    // SAFETY: the other side doesn't write them now.
    assert_eq!(unsafe { mapped.bytes(100, 6) }.unwrap(), b"pixels");
    let (bytes, fds) = host.recv().unwrap().unwrap();
    assert_eq!((bytes.as_slice(), fds.len()), (&b"frame"[..], 0));

    drop(guest);
    assert!(host.wait(Some(Duration::from_secs(5))).unwrap());
    assert!(host.recv().unwrap().is_none(), "the end, not a message");
    assert!(host.send(b"anyone?", &[]).is_err());
}

/// Messages go both ways on one pair, in order.
#[test]
fn both_ends_send_and_receive_in_order() {
    let (host, guest) = Socket::pair().unwrap();
    let guest = Socket::from_fd(guest);
    for n in 0..32u8 {
        host.send(&[n], &[]).unwrap();
        guest.send(&[n, n], &[]).unwrap();
    }
    for n in 0..32u8 {
        assert_eq!(guest.recv().unwrap().unwrap().0, vec![n]);
        assert_eq!(host.recv().unwrap().unwrap().0, vec![n, n]);
    }
    assert!(!host.wait(Some(Duration::ZERO)).unwrap(), "nothing left");
}
