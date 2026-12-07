//! The program's side for any renderer (feature `guest-frames`): the ring
//! of frames a view program exports, and the hello it starts from.
//!
//! For a program whose renderer is not Vello (a Bevy app on the same
//! wgpu): it renders each frame into a texture of its own, and [`Ring`]
//! gets it to the app. The ring is `N` slots made on the program's
//! device, announced to the app ([`ToHost::Buffers`]):
//!
//! - **On the GPU** ([`GPU_TRANSPORT`]: `IOSurface`s on macOS via
//!   `gpu::export_surface`, dma-bufs on Linux via `gpu::export_texture`):
//!   a frame is the caller's texture copied into the slot's on the GPU;
//!   the app's device reads it in place.
//! - **Shared memory** ([`Transport::Shm`]), where frames can't be shared
//!   on the GPU ([`Fallback`] says why): each frame is read back into a
//!   slot of one shared file, which the app uploads.
//!
//! Either way the ring waits for the GPU before it tells the app a frame
//! is ready ([`ToHost::Frame`]), and writes only into a slot the app
//! released. Frames are paced by the app: [`Ring::ready`] is true once
//! the app showed the last frame ([`ToGuest::Tick`]) and a slot is free.
//! [`Ring::wait`] reads the app's messages, handling `Release`, `Tick`,
//! `Resize` (new slots, announced) and a second `Hello` (shared memory,
//! when the app couldn't import the GPU-shared slots) itself, and hands
//! the caller what is for its view ([`Event`]).
//!
//! ```no_run
//! # fn render(_: &wgpu::Device, _: &wgpu::Queue) -> wgpu::Texture { todo!() }
//! use architect_process_view::guest::{self, Event, Ring};
//! use architect_process_view::sock::Socket;
//! # fn main() -> Result<(), guest::GuestError> {
//! let socket = Socket::from_env()?;
//! let hello = guest::wait_for_hello(&socket)?;
//! let (_adapter, device, queue) = pollster::block_on(guest::open_device(&hello.adapter))?;
//! let mut ring = Ring::new(socket, &device, &hello, guest::DEFAULT_SLOTS)?;
//! loop {
//!     let timeout = ring.ready().then_some(std::time::Duration::ZERO);
//!     match ring.wait(timeout)? {
//!         Some(Event::Closed) => return Ok(()),
//!         Some(_) | None => {}
//!     }
//!     if ring.ready() {
//!         let began = std::time::Instant::now();
//!         let texture = render(&device, &queue); // ring.size(), RGBA8
//!         ring.present(&queue, &texture, began)?;
//!     }
//! }
//! # }
//! ```

use std::os::fd::AsFd as _;
use std::time::{Duration, Instant};

use crate::gpu::{self, Exported};
use crate::shm;
use crate::sock::Socket;
use crate::view::{ThemeTokens, ViewInput};
use crate::wire::{self, Adapter, ToGuest, ToHost, Transport};

/// Forces a transport: `shm` (anything else is the GPU-shared one, which
/// falls back to `shm` when it can't).
pub const TRANSPORT_ENV: &str = "ARCHITECT_PROCESS_VIEW_TRANSPORT";

/// The transport frames the GPU shares go by here.
#[cfg(target_os = "linux")]
pub const GPU_TRANSPORT: Transport = Transport::Dmabuf;
/// The transport frames the GPU shares go by here.
#[cfg(target_os = "macos")]
pub const GPU_TRANSPORT: Transport = Transport::IoSurface;

/// Frames in flight: the one shown, the one before it (the app's GPU may
/// still read it), one to draw into.
pub const DEFAULT_SLOTS: u8 = 3;

/// How long the ring waits for the GPU to finish a frame.
const GPU_WAIT: Duration = Duration::from_secs(2);

/// What stopped a guest.
#[derive(Debug, thiserror::Error)]
pub enum GuestError {
    #[error("socket: {0}")]
    Io(#[from] std::io::Error),
    #[error("message: {0}")]
    Wire(#[from] wire::WireError),
    #[error("the app speaks protocol {0}, this program {VERSION}", VERSION = wire::VERSION)]
    Version(u16),
    #[error("no GPU adapter")]
    NoAdapter,
    #[error("GPU device: {0}")]
    Device(#[from] wgpu::RequestDeviceError),
    #[error("GPU: {0}")]
    Gpu(#[from] gpu::GpuError),
    #[error("waiting for the GPU: {0}")]
    Poll(#[from] wgpu::PollError),
    #[error("reading the frame back: {0}")]
    Map(String),
    #[error("the app closed the view before saying hello")]
    NoHello,
    #[error("slots: 1 to {max}, not {0}", max = wire::MAX_SLOTS)]
    Slots(u8),
    #[error("this ring has no GPU device: present pixels")]
    NoDevice,
    #[error("the frames are shared on the GPU: present a texture")]
    NotShm,
    #[error("{got} bytes of pixels, not {want} ({width} × {height} RGBA8)")]
    Pixels {
        got: usize,
        want: usize,
        width: u32,
        height: u32,
    },
}

impl GuestError {
    /// Whether the app closed the view (its socket gone while a message
    /// was on its way to it): how a program ends, not a failure.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        matches!(self, Self::NoHello)
            || matches!(self, Self::Io(e) if matches!(
                e.kind(),
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
            ))
    }
}

/// The app's first message: the pane, its adapter, what it can import.
#[derive(Debug, Clone, PartialEq)]
pub struct Hello {
    /// The pane's size in physical pixels (at least 1 × 1).
    pub width: u32,
    pub height: u32,
    /// The display's scale.
    pub scale: f32,
    /// The GPU adapter the app draws with: render on the same one.
    pub adapter: Adapter,
    /// Whether the app can import frames the GPU shares.
    pub zero_copy: bool,
    pub theme: ThemeTokens,
}

/// Reads the app's messages until its hello (anything before it is
/// dropped), refusing another protocol version.
///
/// # Errors
///
/// The socket breaks or closes first, a message is broken, or the app
/// speaks another version.
pub fn wait_for_hello(socket: &Socket) -> Result<Hello, GuestError> {
    loop {
        let Some((bytes, _)) = socket.recv()? else {
            return Err(GuestError::NoHello);
        };
        if let ToGuest::Hello {
            version,
            width,
            height,
            scale,
            adapter,
            zero_copy,
            theme,
        } = ToGuest::decode(&bytes)?
        {
            if version != wire::VERSION {
                return Err(GuestError::Version(version));
            }
            return Ok(Hello {
                width: width.max(1),
                height: height.max(1),
                scale,
                adapter,
                zero_copy,
                theme,
            });
        }
    }
}

/// Of `adapters`, the app's (by vendor and device id), else the first.
#[must_use]
pub fn pick_adapter<'a>(
    adapters: &'a [wgpu::Adapter],
    want: &Adapter,
) -> Option<&'a wgpu::Adapter> {
    adapters
        .iter()
        .find(|a| {
            let info = a.get_info();
            info.vendor == want.vendor && info.device == want.device
        })
        .or_else(|| adapters.first())
}

/// A device on the app's adapter ([`pick_adapter`] of
/// [`gpu::BACKENDS`]'), with what sharing frames needs of it
/// ([`gpu::sharing_features`]) and the adapter's limits. A renderer that
/// makes its own device asks for the same features of the same adapter.
///
/// # Errors
///
/// There is no adapter, or it refuses the device.
pub async fn open_device(
    want: &Adapter,
) -> Result<(wgpu::Adapter, wgpu::Device, wgpu::Queue), GuestError> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: gpu::BACKENDS,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapters = instance.enumerate_adapters(gpu::BACKENDS).await;
    let adapter = pick_adapter(&adapters, want)
        .cloned()
        .ok_or(GuestError::NoAdapter)?;
    let (device, queue) = adapter
        .request_device(&wgpu::DeviceDescriptor {
            label: Some("process view"),
            required_features: gpu::sharing_features(&adapter),
            required_limits: adapter.limits(),
            ..wgpu::DeviceDescriptor::default()
        })
        .await?;
    Ok((adapter, device, queue))
}

/// Why a ring's frames go through shared memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fallback {
    /// [`TRANSPORT_ENV`] `=shm` asked for it.
    Forced,
    /// The app said it cannot import GPU-shared frames (its hello's
    /// `zero_copy`), or asked again after failing to.
    Host,
    /// This device cannot export them: not Vulkan with
    /// `VULKAN_EXTERNAL_MEMORY_DMA_BUF` (Linux), not Metal (macOS).
    Device,
    /// macOS: the app named no Mach port for the surfaces.
    NoRendezvous,
    /// The device refused to make an exportable texture.
    Export(String),
    /// The program has no GPU device: it renders on the CPU
    /// ([`Ring::cpu`]).
    Cpu,
}

impl Fallback {
    /// The reason as a short name (for a log's field).
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Forced => "forced",
            Self::Host => "host-cannot-import",
            Self::Device => "device-cannot-export",
            Self::NoRendezvous => "no-rendezvous",
            Self::Export(_) => "export-refused",
            Self::Cpu => "cpu",
        }
    }
}

impl std::fmt::Display for Fallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Forced => write!(f, "{TRANSPORT_ENV}=shm asked for it"),
            Self::Host => f.write_str("the app cannot import GPU-shared frames"),
            Self::Device => f.write_str(
                "this GPU device cannot export frames (Linux: Vulkan with \
                 VULKAN_EXTERNAL_MEMORY_DMA_BUF; macOS: Metal)",
            ),
            Self::NoRendezvous => f.write_str("the app named no Mach port for the surfaces"),
            Self::Export(why) => write!(f, "the device refused an exportable texture: {why}"),
            Self::Cpu => f.write_str("the program renders on the CPU"),
        }
    }
}

/// What the app said that is for the program's view.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// One input event, in the view's logical pixels. The next frame
    /// presented says it shows it.
    Input { seq: u64, input: ViewInput },
    /// The app's theme changed.
    Theme(ThemeTokens),
    /// The pane's new size (physical pixels) or scale: the ring's slots
    /// are this size now ([`Ring::size`]); render at it.
    Resized { width: u32, height: u32, scale: f32 },
    /// The app lost its picture (or switched to shared memory): draw one
    /// now, whatever changed.
    Expose,
    /// The app closed the view: stop.
    Closed,
}

/// What presenting a frame took, in microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Presented {
    /// The frame's number, as sent.
    pub seq: u64,
    pub slot: u8,
    /// The copy encoded and submitted.
    pub submit_us: u32,
    /// The wait for the GPU to have done it (and all before it).
    pub wait_us: u32,
    /// Shared memory: the readback into the slot.
    pub memcpy_us: u32,
}

/// A view program's frames: the slots on its device, which the app
/// holds, and the socket to the app.
pub struct Ring {
    socket: Socket,
    /// `None`: a ring of shared memory a CPU renderer writes into.
    device: Option<wgpu::Device>,
    frames: Frames,
    /// macOS: the app's rendezvous, where the surfaces go.
    #[cfg(target_os = "macos")]
    sender: Option<crate::surface::Sender>,
    forced_shm: bool,
    slots: u8,
    scale: f32,
    seq: u64,
    /// The last input event the app sent.
    input: u64,
    /// Whether the app is ready for a frame (it showed the last one).
    credit: bool,
    /// Draw one now, whatever changed.
    expose: bool,
}

impl std::fmt::Debug for Ring {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ring")
            .field("buffers", &self.frames.id)
            .field("size", &(self.frames.width, self.frames.height))
            .field("transport", &self.transport())
            .field("fallback", &self.frames.fallback)
            .finish_non_exhaustive()
    }
}

impl Ring {
    /// `slots` slots of the hello's size on `device` (the program's,
    /// on the hello's adapter), shared on the GPU where the app, the
    /// device and the platform allow (else shared memory, and
    /// [`Self::fallback`] says why), and announced to the app on `socket`.
    ///
    /// # Errors
    ///
    /// `slots` is 0 or more than [`wire::MAX_SLOTS`], the shared memory
    /// could not be made, or the socket (or Mach port) is broken.
    pub fn new(
        socket: Socket,
        device: &wgpu::Device,
        hello: &Hello,
        slots: u8,
    ) -> Result<Self, GuestError> {
        if slots == 0 || slots > wire::MAX_SLOTS {
            return Err(GuestError::Slots(slots));
        }
        let forced_shm = std::env::var(TRANSPORT_ENV).is_ok_and(|v| v == "shm");
        // macOS: the surfaces go to the app's rendezvous, if it named one
        // (not looked up when shared memory is forced).
        #[cfg(target_os = "macos")]
        let sender = if forced_shm {
            None
        } else {
            crate::surface::Sender::from_env().ok().flatten()
        };
        #[cfg(target_os = "macos")]
        let reachable = sender.is_some();
        #[cfg(target_os = "linux")]
        let reachable = true;
        let share = if forced_shm {
            Err(Fallback::Forced)
        } else if !hello.zero_copy {
            Err(Fallback::Host)
        } else if !gpu::can_share(device) {
            Err(Fallback::Device)
        } else if !reachable {
            Err(Fallback::NoRendezvous)
        } else {
            Ok(())
        };
        let frames = Frames::new(Some(device), (hello.width, hello.height), 1, slots, share)?;
        let ring = Self {
            socket,
            device: Some(device.clone()),
            frames,
            #[cfg(target_os = "macos")]
            sender,
            forced_shm,
            slots,
            scale: hello.scale,
            seq: 0,
            input: 0,
            credit: true,
            expose: true,
        };
        ring.announce()?;
        Ok(ring)
    }

    /// `slots` slots of the hello's size in shared memory, for a program
    /// that renders on the CPU ([`Self::present_pixels`]), announced to
    /// the app on `socket`. No GPU is touched.
    ///
    /// # Errors
    ///
    /// As [`Self::new`].
    pub fn cpu(socket: Socket, hello: &Hello, slots: u8) -> Result<Self, GuestError> {
        if slots == 0 || slots > wire::MAX_SLOTS {
            return Err(GuestError::Slots(slots));
        }
        let frames = Frames::new(
            None,
            (hello.width, hello.height),
            1,
            slots,
            Err(Fallback::Cpu),
        )?;
        let ring = Self {
            socket,
            device: None,
            frames,
            #[cfg(target_os = "macos")]
            sender: None,
            forced_shm: false,
            slots,
            scale: hello.scale,
            seq: 0,
            input: 0,
            credit: true,
            expose: true,
        };
        ring.announce()?;
        Ok(ring)
    }

    /// The socket to the app.
    #[must_use]
    pub const fn socket(&self) -> &Socket {
        &self.socket
    }

    /// The slots' size in physical pixels: what to render at.
    #[must_use]
    pub const fn size(&self) -> (u32, u32) {
        (self.frames.width, self.frames.height)
    }

    /// The display's scale.
    #[must_use]
    pub const fn scale(&self) -> f32 {
        self.scale
    }

    /// How the frames travel now.
    #[must_use]
    pub const fn transport(&self) -> Transport {
        self.frames.transport()
    }

    /// Why the frames go through shared memory, when they do.
    #[must_use]
    pub const fn fallback(&self) -> Option<&Fallback> {
        self.frames.fallback.as_ref()
    }

    /// The current buffers' id.
    #[must_use]
    pub const fn buffers(&self) -> u64 {
        self.frames.id
    }

    /// The last input event the app sent (0 for none).
    #[must_use]
    pub const fn last_input(&self) -> u64 {
        self.input
    }

    /// Whether the app asked for a picture whatever changed (an expose, a
    /// resize, a new hello) since the last frame presented.
    #[must_use]
    pub const fn exposed(&self) -> bool {
        self.expose
    }

    /// Whether the app can take a frame now: it showed the last one and
    /// a slot is free.
    #[must_use]
    pub fn ready(&self) -> bool {
        self.credit && self.frames.free_slot().is_some()
    }

    fn announce(&self) -> Result<(), GuestError> {
        let bytes = self.frames.message().encode()?;
        match &self.frames.slots {
            #[cfg(target_os = "linux")]
            Slots::Gpu(slots) => {
                let fds: Vec<_> = slots.iter().map(|e| e.fd.as_fd()).collect();
                self.socket.send(&bytes, &fds)?;
            }
            // The surfaces first, on the Mach port; then the message that
            // names them.
            #[cfg(target_os = "macos")]
            Slots::Gpu(slots) => {
                let surfaces: Vec<_> = slots.iter().map(|e| e.surface.clone()).collect();
                if let Some(sender) = &self.sender {
                    sender.send(self.frames.id, &surfaces)?;
                }
                self.socket.send(&bytes, &[])?;
            }
            Slots::Shm { map, .. } => self.socket.send(&bytes, &[map.as_fd()])?,
        }
        Ok(())
    }

    /// Waits up to `timeout` (`None`: for ever) for a message from the
    /// app and handles it: `None` if none came, or it was the ring's own
    /// (a release, a tick).
    ///
    /// # Errors
    ///
    /// The socket breaks, a message is broken, or new slots (a resize)
    /// could not be made or announced.
    pub fn wait(&mut self, timeout: Option<Duration>) -> Result<Option<Event>, GuestError> {
        if !self.socket.wait(timeout)? {
            return Ok(None);
        }
        let Some((bytes, _)) = self.socket.recv()? else {
            return Ok(Some(Event::Closed));
        };
        self.handle(ToGuest::decode(&bytes)?)
    }

    /// One message from the app (read elsewhere): what is for the view.
    ///
    /// # Errors
    ///
    /// New slots (a resize) could not be made or announced.
    pub fn handle(&mut self, message: ToGuest) -> Result<Option<Event>, GuestError> {
        Ok(match message {
            ToGuest::Input { seq, input } => {
                self.input = seq;
                Some(Event::Input { seq, input })
            }
            ToGuest::Release { buffers, slot } => {
                if buffers == self.frames.id
                    && let Some(held) = self.frames.held.get_mut(usize::from(slot))
                {
                    *held = false;
                }
                None
            }
            ToGuest::Resize {
                width,
                height,
                scale,
            } => {
                self.scale = scale;
                let size = (width.max(1), height.max(1));
                if size != self.size() {
                    let id = self.frames.id.saturating_add(1);
                    // As they were shared: the same reason, if not.
                    let share = self.frames.fallback.clone().map_or(Ok(()), Err);
                    self.frames = Frames::new(self.device.as_ref(), size, id, self.slots, share)?;
                    self.announce()?;
                }
                self.expose = true;
                self.credit = true;
                Some(Event::Resized {
                    width: size.0,
                    height: size.1,
                    scale,
                })
            }
            ToGuest::Expose => {
                self.expose = true;
                self.credit = true;
                Some(Event::Expose)
            }
            ToGuest::Tick => {
                self.credit = true;
                None
            }
            ToGuest::Theme(theme) => Some(Event::Theme(theme)),
            // Again: a new pane for this program, or the app could not
            // import the GPU-shared slots (it asks for shared memory).
            ToGuest::Hello { zero_copy, .. } => {
                if !zero_copy && self.frames.shared() {
                    let id = self.frames.id.saturating_add(1);
                    self.frames = Frames::new(
                        self.device.as_ref(),
                        self.size(),
                        id,
                        self.slots,
                        Err(Fallback::Host),
                    )?;
                }
                self.expose = true;
                self.credit = true;
                self.announce()?;
                Some(Event::Expose)
            }
        })
    }

    /// `texture` (a texture of the ring's device, [`Self::size`],
    /// RGBA8 (`Rgba8Unorm` or `Rgba8UnormSrgb`: the bytes are copied as
    /// they are), with `COPY_SRC`) as the next frame: copied into a free
    /// slot with `queue`, waited for, and sent to the app, saying it
    /// shows the last input event and took from `began` until its pixels
    /// were ready. `None` (nothing sent) while not [`Self::ready`].
    ///
    /// # Errors
    ///
    /// The GPU is lost or the readback fails, or the socket is broken.
    pub fn present(
        &mut self,
        queue: &wgpu::Queue,
        texture: &wgpu::Texture,
        began: Instant,
    ) -> Result<Option<Presented>, GuestError> {
        let device = self.device.clone().ok_or(GuestError::NoDevice)?;
        let Some(slot) = self.frames.free_slot().filter(|_| self.credit) else {
            return Ok(None);
        };
        let times = self.frames.copy_in(&device, queue, texture, slot)?;
        self.sent(slot, times, began).map(Some)
    }

    /// `rgba` (rows packed, [`Self::size`], RGBA8) as the next frame,
    /// written into a free slot of the shared memory and sent to the app,
    /// as [`Self::present`]. `None` (nothing sent) while not
    /// [`Self::ready`].
    ///
    /// # Errors
    ///
    /// The frames are shared on the GPU (present a texture), `rgba` is
    /// not the slots' size, or the socket is broken.
    pub fn present_pixels(
        &mut self,
        rgba: &[u8],
        began: Instant,
    ) -> Result<Option<Presented>, GuestError> {
        let Slots::Shm { map, .. } = &self.frames.slots else {
            return Err(GuestError::NotShm);
        };
        let (width, height) = self.size();
        let want = usize::try_from(u64::from(width) * u64::from(height) * 4)
            .map_err(|_| gpu::GpuError::Range)?;
        if rgba.len() != want {
            return Err(GuestError::Pixels {
                got: rgba.len(),
                want,
                width,
                height,
            });
        }
        let Some(slot) = self.frames.free_slot().filter(|_| self.credit) else {
            return Ok(None);
        };
        let copying = Instant::now();
        let start = want
            .checked_mul(usize::from(slot))
            .ok_or(gpu::GpuError::Range)?;
        // SAFETY: the slot is free (the app doesn't hold it, and reads it
        // only after the frame's message); nothing else here writes it.
        let dest = unsafe { map.bytes_mut(start, want) }.ok_or(gpu::GpuError::Range)?;
        dest.copy_from_slice(rgba);
        let times = Presented {
            memcpy_us: micros_since(copying),
            ..Presented::default()
        };
        self.sent(slot, times, began).map(Some)
    }

    /// `slot` holds the next frame: the app is told.
    fn sent(
        &mut self,
        slot: u8,
        mut times: Presented,
        began: Instant,
    ) -> Result<Presented, GuestError> {
        self.expose = false;
        self.credit = false;
        if let Some(held) = self.frames.held.get_mut(usize::from(slot)) {
            *held = true;
        }
        self.seq = self.seq.saturating_add(1);
        let frame = ToHost::Frame {
            buffers: self.frames.id,
            slot,
            seq: self.seq,
            input: self.input,
            render_us: micros_since(began),
        };
        self.socket.send(&frame.encode()?, &[])?;
        times.seq = self.seq;
        times.slot = slot;
        Ok(times)
    }

    /// Whether [`TRANSPORT_ENV`] forced shared memory.
    #[must_use]
    pub const fn forced_shm(&self) -> bool {
        self.forced_shm
    }
}

/// Microseconds since `at`, saturating.
fn micros_since(at: Instant) -> u32 {
    u32::try_from(at.elapsed().as_micros()).unwrap_or(u32::MAX)
}

/// The frames' memory: the slots, which the app holds, and how they are
/// shared.
struct Frames {
    id: u64,
    width: u32,
    height: u32,
    slots: Slots,
    /// Whether the app holds each slot.
    held: Vec<bool>,
    /// Why the slots are shared memory, when they are.
    fallback: Option<Fallback>,
}

enum Slots {
    /// One texture per slot the app's GPU reads in place.
    Gpu(Vec<Exported>),
    /// One shared file holding every slot, rows packed (`width * 4`
    /// bytes), and (with a device) a readback buffer with rows padded
    /// the way wgpu copies them.
    Shm {
        map: shm::Shared,
        readback: Option<(wgpu::Buffer, u32)>,
    },
}

/// One slot's texture, exported.
fn export(device: &wgpu::Device, width: u32, height: u32) -> Result<Exported, gpu::GpuError> {
    #[cfg(target_os = "linux")]
    let exported = gpu::export_texture(device, width, height);
    #[cfg(target_os = "macos")]
    let exported = gpu::export_surface(device, width, height);
    exported
}

impl Frames {
    /// `count` slots for frames of `size`. `share` is whether they can
    /// be GPU-shared, or why not; a device that then refuses to export is
    /// one more reason.
    fn new(
        device: Option<&wgpu::Device>,
        (width, height): (u32, u32),
        id: u64,
        count: u8,
        share: Result<(), Fallback>,
    ) -> Result<Self, GuestError> {
        let exported = share.and_then(|()| {
            let device = device.ok_or(Fallback::Cpu)?;
            (0..count)
                .map(|_| export(device, width, height))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| Fallback::Export(e.to_string()))
        });
        let (slots, fallback) = match exported {
            Ok(slots) => (Slots::Gpu(slots), None),
            Err(why) => (shm_slots(device, (width, height), count)?, Some(why)),
        };
        Ok(Self {
            id,
            width,
            height,
            slots,
            held: vec![false; usize::from(count)],
            fallback,
        })
    }

    const fn shared(&self) -> bool {
        matches!(self.slots, Slots::Gpu(_))
    }

    const fn transport(&self) -> Transport {
        match self.slots {
            Slots::Gpu(_) => GPU_TRANSPORT,
            Slots::Shm { .. } => Transport::Shm,
        }
    }

    /// The message announcing these buffers.
    fn message(&self) -> ToHost {
        let (stride, offset, modifier) = match &self.slots {
            Slots::Gpu(slots) => layout(slots.first()),
            Slots::Shm { .. } => (self.width.saturating_mul(4), 0, gpu::LINEAR),
        };
        ToHost::Buffers {
            id: self.id,
            transport: self.transport(),
            width: self.width,
            height: self.height,
            slots: u8::try_from(self.held.len()).unwrap_or(u8::MAX),
            stride,
            offset,
            modifier,
        }
    }

    fn free_slot(&self) -> Option<u8> {
        self.held
            .iter()
            .position(|held| !held)
            .and_then(|i| u8::try_from(i).ok())
    }

    /// Copies `texture` (this size, RGBA8) into `slot`, and waits for it
    /// to be there: the fence the wire asks for is on this side.
    fn copy_in(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        texture: &wgpu::Texture,
        slot: u8,
    ) -> Result<Presented, GuestError> {
        let submitting = Instant::now();
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("process view frame"),
        });
        let size = wgpu::Extent3d {
            width: self.width,
            height: self.height,
            depth_or_array_layers: 1,
        };
        match &self.slots {
            // On the GPU, into the memory the app's device reads.
            Slots::Gpu(slots) => {
                let to = slots.get(usize::from(slot)).ok_or(gpu::GpuError::Range)?;
                encoder.copy_texture_to_texture(
                    texture.as_image_copy(),
                    to.texture.as_image_copy(),
                    size,
                );
            }
            Slots::Shm { readback, .. } => {
                let (readback, padded) = readback.as_ref().ok_or(GuestError::NoDevice)?;
                encoder.copy_texture_to_buffer(
                    texture.as_image_copy(),
                    wgpu::TexelCopyBufferInfo {
                        buffer: readback,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(*padded),
                            rows_per_image: Some(self.height),
                        },
                    },
                    size,
                );
            }
        }
        let submitted = queue.submit([encoder.finish()]);
        let submit_us = micros_since(submitting);
        match &self.slots {
            // The frame's pixels are in the slot before the app is told.
            Slots::Gpu(_) => {
                let waiting = Instant::now();
                device.poll(wgpu::PollType::Wait {
                    submission_index: Some(submitted),
                    timeout: Some(GPU_WAIT),
                })?;
                Ok(Presented {
                    submit_us,
                    wait_us: micros_since(waiting),
                    ..Presented::default()
                })
            }
            Slots::Shm { map, readback } => {
                let (readback, padded) = readback.as_ref().ok_or(GuestError::NoDevice)?;
                // Its readback's mapping waits for the copy.
                let (wait_us, memcpy_us) =
                    self.read_back(device, (map, readback, *padded), slot)?;
                Ok(Presented {
                    submit_us,
                    wait_us,
                    memcpy_us,
                    ..Presented::default()
                })
            }
        }
    }

    /// The readback buffer's frame into `slot` of the shared memory, its
    /// rows' padding dropped: the microseconds waited for the GPU, and
    /// those the copy into the slot took.
    fn read_back(
        &self,
        device: &wgpu::Device,
        (map, readback, padded): (&shm::Shared, &wgpu::Buffer, u32),
        slot: u8,
    ) -> Result<(u32, u32), GuestError> {
        let waiting = Instant::now();
        let range = readback.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        range.map_async(wgpu::MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
        device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(GPU_WAIT),
        })?;
        rx.recv_timeout(GPU_WAIT)
            .map_err(|_| GuestError::Map("the readback never mapped".into()))?
            .map_err(|e| GuestError::Map(e.to_string()))?;
        let wait_us = micros_since(waiting);
        let copying = Instant::now();
        {
            let bytes = range
                .get_mapped_range()
                .map_err(|e| GuestError::Map(e.to_string()))?;
            let row = usize::try_from(self.width)
                .map_err(|_| gpu::GpuError::Range)?
                .saturating_mul(4);
            let padded = usize::try_from(padded).map_err(|_| gpu::GpuError::Range)?;
            let height = usize::try_from(self.height).map_err(|_| gpu::GpuError::Range)?;
            let slot_len = row.saturating_mul(height);
            let base = usize::from(slot).saturating_mul(slot_len);
            // SAFETY: the app reads a slot only after this frame's message
            // names it, and holds none it was not sent (this one is free);
            // nothing else in this process touches the mapping.
            let dest = unsafe { map.bytes_mut(base, slot_len) }.ok_or(gpu::GpuError::Range)?;
            for (y, out) in dest.chunks_exact_mut(row).enumerate() {
                let from = y.saturating_mul(padded);
                if let Some(src) = bytes.get(from..from.saturating_add(row)) {
                    out.copy_from_slice(src);
                }
            }
        }
        readback.unmap();
        Ok((wait_us, micros_since(copying)))
    }
}

/// A GPU-shared slot's `(stride, offset, modifier)`, as the buffers'
/// message says them.
#[cfg(target_os = "linux")]
fn layout(slot: Option<&Exported>) -> (u32, u32, u64) {
    slot.map_or((0, 0, gpu::LINEAR), |e| (e.stride, e.offset, e.modifier))
}

/// A GPU-shared slot's `(stride, offset, modifier)`, as the buffers'
/// message says them.
#[cfg(target_os = "macos")]
fn layout(slot: Option<&Exported>) -> (u32, u32, u64) {
    (slot.map_or(0, |e| e.surface.stride()), 0, gpu::LINEAR)
}

/// Shared-memory slots for `count` frames of `width` × `height`.
fn shm_slots(
    device: Option<&wgpu::Device>,
    (width, height): (u32, u32),
    count: u8,
) -> Result<Slots, GuestError> {
    let row = width.checked_mul(4).ok_or(gpu::GpuError::Range)?;
    let padded = row
        .checked_next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
        .ok_or(gpu::GpuError::Range)?;
    let slot_len = usize::try_from(u64::from(row).saturating_mul(u64::from(height)))
        .map_err(|_| gpu::GpuError::Range)?;
    let len = slot_len
        .checked_mul(usize::from(count))
        .ok_or(gpu::GpuError::Range)?;
    let map = shm::Shared::create(len)?;
    let readback = device.map(|device| {
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("process view readback"),
            size: u64::from(padded).saturating_mul(u64::from(height)),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        (buffer, padded)
    });
    Ok(Slots::Shm { map, readback })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_fallback_has_its_own_name() {
        let reasons = [
            Fallback::Forced,
            Fallback::Host,
            Fallback::Device,
            Fallback::NoRendezvous,
            Fallback::Export("no memory type fits the image".into()),
            Fallback::Cpu,
        ];
        let names: std::collections::BTreeSet<_> = reasons.iter().map(Fallback::name).collect();
        assert_eq!(names.len(), reasons.len());
        assert!(reasons.iter().all(|reason| !reason.to_string().is_empty()));
    }
}
