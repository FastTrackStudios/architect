//! Frames on the GPU, through the host's importer, as an app's widget
//! gets them: the view program renders on its own device; the importer
//! hands each window's device a texture of its own. Run by hand
//! (`-- --ignored`): they draw on the GPU.

use std::time::Duration;

use architect_process_view::gpu;
use architect_process_view::guest::TRANSPORT_ENV;
use architect_process_view::host::{self, Frame, Importer};
use architect_process_view::wire::Transport;

use crate::session::{GREEN, key, program, woken};
use crate::until;

const W: u32 = 96;
const H: u32 = 64;

struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    adapter: architect_process_view::wire::Adapter,
}

fn device() -> Gpu {
    pollster::block_on(async {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: gpu::BACKENDS,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                ..Default::default()
            })
            .await
            .expect("a GPU adapter");
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                required_features: gpu::sharing_features(&adapter),
                ..Default::default()
            })
            .await
            .expect("a device");
        Gpu {
            device,
            queue,
            adapter: gpu::adapter_info(&adapter),
        }
    })
}

/// The pixels of `texture` (RGBA8, `W` × `H`) read back on `gpu`.
fn read_back(gpu: &Gpu, texture: &wgpu::Texture) -> Vec<u8> {
    let padded = (W * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: u64::from(padded * H),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded),
                rows_per_image: Some(H),
            },
        },
        wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        },
    );
    gpu.queue.submit([encoder.finish()]);
    buffer.slice(..).map_async(wgpu::MapMode::Read, |_| {});
    gpu.device
        .poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(Duration::from_secs(5)),
        })
        .unwrap();
    let data = buffer.slice(..).get_mapped_range().unwrap();
    data.chunks(padded as usize)
        .flat_map(|row| row[..(W * 4) as usize].to_vec())
        .collect()
}

fn assert_green(gpu: &Gpu, frame: &Frame) {
    assert_eq!((frame.width, frame.height), (W, H));
    let pixels = read_back(gpu, &frame.texture);
    assert!(
        pixels.chunks(4).all(|p| p == GREEN),
        "every pixel green; first: {:?}",
        &pixels[..4]
    );
}

/// Paints on `gpu` until the importer gives a frame (and the session's
/// transport is `transport`).
fn paint(
    importer: &mut Importer,
    gpu: &Gpu,
    woken: &std::sync::mpsc::Receiver<()>,
    transport: Transport,
) -> Frame {
    until(
        woken,
        Duration::from_secs(30),
        "a frame on this device",
        || {
            let frame = importer.paint(&gpu.device, &gpu.queue, &gpu.adapter, (W, H, 1.0));
            frame.filter(|_| importer.session().snapshot().transport == Some(transport))
        },
    )
}

/// Two windows, two devices: each gets the program's frames as a texture
/// of its own device.
fn two_devices(name: &str, program: host::Program, transport: Transport) {
    let key = key(name);
    let session = host::session(&key, &program);
    let woken = woken(&session);
    let mut importer = Importer::new(session.clone());
    let one = device();
    let frame = paint(&mut importer, &one, &woken, transport);
    assert_green(&one, &frame);
    let two = device();
    let other = paint(&mut importer, &two, &woken, transport);
    // A texture of the other device (another instance) would not read
    // back on this one: wgpu panics on an id that isn't its own.
    assert_green(&two, &other);
    // Back on the first: its own textures again.
    let again = paint(&mut importer, &one, &woken, transport);
    assert_green(&one, &again);
    importer.forget_device(&two.device);
    drop(importer);
    host::end(&key);
}

#[test]
#[ignore = "draws on the GPU"]
fn frames_shared_on_the_gpu_reach_each_device() {
    #[cfg(target_os = "macos")]
    let shared = Transport::IoSurface;
    #[cfg(target_os = "linux")]
    let shared = Transport::Dmabuf;
    two_devices("gpu-shared", program("gpu"), shared);
}

#[test]
#[ignore = "draws on the GPU"]
fn frames_in_shared_memory_reach_each_device() {
    two_devices(
        "gpu-shm",
        program("gpu").env(TRANSPORT_ENV, "shm"),
        Transport::Shm,
    );
}
