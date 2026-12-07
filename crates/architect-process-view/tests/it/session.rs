//! Sessions with a real program: this test binary, run again with
//! [`GUEST_ENV`] set, is the view program ([`guest_program`]), serving
//! frames with the `guest-frames` ring. With no window, the host greets
//! and takes frames as a pane's paint would (`greet_without_window`,
//! `take_frames_without_window`).

use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use architect_process_view::ViewInput;
use architect_process_view::guest::{self, Event, Ring};
use architect_process_view::host::{self, Program, Restart, Session, Status};
use architect_process_view::sock::Socket;
use architect_process_view::wire::{Adapter, Transport};

use crate::until;

/// Set for the view program: `cpu` (shared memory, no GPU) or `gpu` (a
/// wgpu device on the app's adapter, frames shared on the GPU where
/// they can be).
pub const GUEST_ENV: &str = "APV_TEST_GUEST";
/// A file: the program exits (status 3) after its second frame unless
/// the file is there, and makes it (so it dies once).
const DIE_ONCE_ENV: &str = "APV_TEST_DIE_ONCE";
/// The program exits (status 3) after its second frame, every time.
const DIE_ENV: &str = "APV_TEST_DIE";

/// The colour every frame is.
pub const GREEN: [u8; 4] = [0, 255, 0, 255];

/// This binary as the view program, in `mode`.
pub fn program(mode: &str) -> Program {
    Program::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "session::guest_program",
            "--ignored",
            "--test-threads=1",
            "-q",
        ])
        .env(GUEST_ENV, mode)
}

/// A key no other test uses.
pub fn key(name: &str) -> String {
    format!("{name}-{}", std::process::id())
}

/// The session's wake, as a channel.
pub fn woken(session: &Session) -> mpsc::Receiver<()> {
    let (tx, rx) = mpsc::channel();
    session.attach_wake(Some(Arc::new(move || {
        let _ = tx.send(());
    })));
    rx
}

#[test]
#[ignore = "the view program the session tests run; does nothing on its own"]
fn guest_program() {
    let Ok(mode) = std::env::var(GUEST_ENV) else {
        return;
    };
    let code = match serve(&mode) {
        Ok(()) => 0,
        Err(e) if e.is_closed() => 0,
        Err(e) => {
            eprintln!("test view program: {e}");
            1
        }
    };
    std::process::exit(code);
}

fn dies_now(frames: u32) -> bool {
    if frames < 2 {
        return false;
    }
    if std::env::var_os(DIE_ENV).is_some() {
        return true;
    }
    if let Some(marker) = std::env::var_os(DIE_ONCE_ENV) {
        let marker = std::path::PathBuf::from(marker);
        if !marker.exists() {
            std::fs::write(&marker, b"died").unwrap();
            return true;
        }
    }
    false
}

fn serve(mode: &str) -> Result<(), guest::GuestError> {
    let socket = Socket::from_env()?;
    let hello = guest::wait_for_hello(&socket)?;
    let gpu = if mode == "gpu" {
        let (_, device, queue) = pollster::block_on(guest::open_device(&hello.adapter))?;
        Some((device, queue))
    } else {
        None
    };
    let mut ring = match &gpu {
        Some((device, _)) => Ring::new(socket, device, &hello, guest::DEFAULT_SLOTS)?,
        None => Ring::cpu(socket, &hello, guest::DEFAULT_SLOTS)?,
    };
    let mut frames = 0u32;
    loop {
        let timeout = ring.ready().then_some(Duration::ZERO);
        if let Some(Event::Closed) = ring.wait(timeout)? {
            return Ok(());
        }
        if !ring.ready() {
            continue;
        }
        let began = Instant::now();
        let (width, height) = ring.size();
        match &gpu {
            Some((device, queue)) => {
                let texture = green_texture(device, queue, (width, height));
                ring.present(queue, &texture, began)?;
            }
            None => {
                let pixels = GREEN.repeat((width * height) as usize);
                ring.present_pixels(&pixels, began)?;
            }
        }
        frames += 1;
        if dies_now(frames) {
            std::process::exit(3);
        }
    }
}

/// A texture of `size` cleared to [`GREEN`] on the GPU.
fn green_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    (width, height): (u32, u32),
) -> wgpu::Texture {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("test frame"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    drop(encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: None,
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: &view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color::GREEN),
                store: wgpu::StoreOp::Store,
            },
        })],
        ..Default::default()
    }));
    queue.submit([encoder.finish()]);
    texture
}

/// Greets and takes frames until `done` says so of the snapshot.
fn serve_until(
    session: &Session,
    woken: &mpsc::Receiver<()>,
    what: &str,
    done: impl Fn(&host::Snapshot) -> bool,
) -> host::Snapshot {
    until(woken, Duration::from_secs(30), what, || {
        session.greet_without_window(64, 32, Adapter::default());
        session.take_frames_without_window();
        let snap = session.snapshot();
        done(&snap).then_some(snap)
    })
}

#[test]
fn a_session_shows_a_programs_frames_over_shared_memory() {
    let key = key("shm");
    let session = host::session(&key, &program("cpu"));
    let woken = woken(&session);
    let snap = serve_until(&session, &woken, "five frames", |s| s.frames >= 5);
    assert_eq!(snap.status, Status::Running);
    assert_eq!(snap.transport, Some(Transport::Shm));
    assert_eq!(snap.size, Some((64, 32)));
    assert!(snap.pid.is_some());
    assert!(snap.render.frames >= 5);

    // Input reaches the program, and a frame says it shows it.
    session.input(ViewInput::Focus(true));
    serve_until(&session, &woken, "a frame showing the input", |s| {
        s.input_to_frame.frames >= 1
    });

    host::end(&key);
    assert!(host::find(&key).is_none());
    assert_eq!(
        session.snapshot().status,
        Status::Stopped("stopped by the app".into())
    );
}

#[test]
fn a_program_that_dies_is_started_again() {
    let dir = tempfile::tempdir().unwrap();
    let key = key("restart");
    let restart = Restart {
        attempts: 2,
        backoff: Duration::from_millis(10),
        max_backoff: Duration::from_millis(50),
        stable: Duration::from_secs(60),
    };
    let program = program("cpu")
        .env(DIE_ONCE_ENV, dir.path().join("died").display().to_string())
        .restart(restart);
    let session = Session::start(&key, program);
    let woken = woken(&session);
    let first = session.snapshot().pid;
    let snap = serve_until(&session, &woken, "running again after dying", |s| {
        s.generation >= 2 && s.status == Status::Running && s.frames >= 4
    });
    assert_eq!(snap.generation, 2, "started again once");
    assert_ne!(snap.pid, first);
    assert!(dir.path().join("died").exists());
    session.stop();
}

#[test]
fn a_program_out_of_restarts_stays_stopped_until_asked() {
    let key = key("stopped");
    let session = Session::start(&key, program("cpu").env(DIE_ENV, "1"));
    let woken = woken(&session);
    let snap = serve_until(
        &session,
        &woken,
        "stopped, saying why",
        |s| matches!(&s.status, Status::Stopped(why) if why.contains("exited with status 3")),
    );
    let generation = snap.generation;
    // Restarted by hand: a new start.
    session.restart();
    assert_eq!(session.snapshot().generation, generation + 1);
    session.stop();
}

#[test]
fn sessions_by_key_restart_on_a_new_stamp_retire_and_reap() {
    let key = key("registry");
    let program = program("cpu");
    let session = host::session(&key, &program);
    assert!(Arc::ptr_eq(&session, &host::session(&key, &program)));
    let generation = session.snapshot().generation;
    // Another copy of the program: started again in place.
    let again = host::session(&key, &program.clone().stamp("2"));
    assert!(Arc::ptr_eq(&session, &again));
    assert_eq!(session.snapshot().generation, generation + 1);
    assert_eq!(session.program().stamp, "2");

    // No pane shows it: reaped.
    host::park(&key);
    assert!(host::away(&key).is_some());
    host::unpark(&key);
    assert!(host::away(&key).is_none());
    host::park(&key);
    let ended = host::reap(Duration::ZERO, |_| true);
    assert!(ended.contains(&key), "{ended:?}");
    assert!(host::find(&key).is_none());

    // Retired: its restart starts nothing.
    let key = self::key("retired");
    let session = host::session(&key, &program);
    host::retire(&key, "its grant was taken back");
    session.restart();
    assert_eq!(
        session.snapshot().status,
        Status::Stopped("its grant was taken back".into())
    );
}
