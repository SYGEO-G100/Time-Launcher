//! Frame generation (a Horizon setting, off by default): FSR 3.1's frame interpolation
//! makes a frame halfway between each two real ones. The world, without the hand and
//! HUD, is kept at the screen's size each frame; optical flow and the interpolation run
//! on it, the hand and HUD are drawn over the made frame as over the real one, and a
//! present thread shows the made frame, then the real one half a real frame later.
//!
//! The renderer draws into frames of its own while this is on; the present thread
//! copies each to the swapchain, which it alone acquires and presents.

mod interpolation;
mod motion;
mod optical_flow;

use glam::{DMat4, DVec3, Mat4};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// Frames to draw into: a pair being drawn, a pair waiting and a pair being shown.
const FRAMES: usize = 6;

/// `HORIZON_FRAMEGEN_DEBUG=generated`: show only made frames (AMD's debug view), so a
/// screenshot or an offscreen frame is the made one; `motion`: the same, each made frame
/// showing what moved on its own in blue (its motion vectors in red and green).
pub(super) fn generated_only() -> bool {
    debug().is_some()
}

fn debug() -> Option<&'static str> {
    static DEBUG: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    DEBUG
        .get_or_init(|| {
            std::env::var("HORIZON_FRAMEGEN_DEBUG")
                .ok()
                .filter(|v| v == "generated" || v == "motion")
        })
        .as_deref()
}

pub struct FrameGen {
    pub on: bool,
    /// The present thread failed to show a frame (or died): until the renderer has
    /// acquired a frame itself, the normal path runs and handles the surface.
    pub paused: bool,
    gpu: Option<Gpu>,
    presenter: Option<Presenter>,
    /// When the last real frame was handed over, and the time between real frames.
    last: Option<Instant>,
    interval: Duration,
    /// The last frame's unjittered `view_proj` and camera.
    previous: Option<(DMat4, DVec3)>,
    /// The last frame's hand vertices and the bob and view they were drawn with.
    hand: Vec<crate::mesher::Vertex>,
    hand_view: Mat4,
    /// Offscreen, the frame the made frame is drawn into.
    offscreen_generated: Option<wgpu::Texture>,
    /// Motion vectors for what moves on its own, made on the first frame.
    motion: Option<motion::ObjectMotion>,
    /// Real frames and made ones handed to the screen since `shown_since`, and the share
    /// of real frames that had a made frame over the last half second (the F3 screen's),
    /// `None` while off.
    real: u32,
    made: u32,
    shown_since: Instant,
    pub made_share: Option<f32>,
}

/// What runs on the GPU for one screen size.
struct Gpu {
    size: [u32; 2],
    flow: optical_flow::OpticalFlow,
    interpolation: interpolation::Interpolation,
    /// This frame's world at the screen's size, and bindings that copy it or the
    /// interpolation's output (`Post::finish_with`).
    world: wgpu::TextureView,
    world_group: wgpu::BindGroup,
    output_group: wgpu::BindGroup,
    /// The next interpolation has no previous frame.
    reset: bool,
}

pub(super) fn offer(
    adapter: &wgpu::Adapter,
    device: &wgpu::Device,
    config: &wgpu::SurfaceConfiguration,
) -> crate::graphics::FrameGenerationOffer {
    use crate::graphics::FrameGenerationOffer as Offer;
    if adapter.get_info().device_type == wgpu::DeviceType::Cpu {
        return Offer::Software;
    }
    let limits = device.limits();
    if config.width > limits.max_texture_dimension_2d
        || config.height > limits.max_texture_dimension_2d
        || !config.usage.contains(wgpu::TextureUsages::COPY_DST)
    {
        return Offer::Unsupported;
    }
    let field_size = u64::from(config.width)
        .saturating_mul(u64::from(config.height))
        .saturating_mul(4);
    if field_size > u64::from(limits.max_storage_buffer_binding_size)
        || field_size > limits.max_buffer_size
    {
        return Offer::Unsupported;
    }
    let supports = |format: wgpu::TextureFormat,
                    usages: wgpu::TextureUsages,
                    filterable: bool| {
        let features = adapter.get_texture_format_features(format);
        features.allowed_usages.contains(usages)
            && (!filterable
                || features
                    .flags
                    .contains(wgpu::TextureFormatFeatureFlags::FILTERABLE))
    };
    let target_usages = wgpu::TextureUsages::RENDER_ATTACHMENT
        | wgpu::TextureUsages::TEXTURE_BINDING
        | wgpu::TextureUsages::COPY_SRC
        | wgpu::TextureUsages::COPY_DST;
    let rgba16_usages = wgpu::TextureUsages::STORAGE_BINDING
        | wgpu::TextureUsages::TEXTURE_BINDING
        | wgpu::TextureUsages::COPY_SRC
        | wgpu::TextureUsages::RENDER_ATTACHMENT;
    let storage_usages = wgpu::TextureUsages::STORAGE_BINDING
        | wgpu::TextureUsages::TEXTURE_BINDING
        | wgpu::TextureUsages::COPY_SRC;
    let linear = config.format.remove_srgb_suffix();
    if supports(config.format, target_usages, true)
        && supports(linear, wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC, true)
        && supports(wgpu::TextureFormat::Rgba16Float, rgba16_usages, true)
        && supports(
            wgpu::TextureFormat::Depth32Float,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            false,
        )
        && supports(wgpu::TextureFormat::Rgba8Unorm, storage_usages, true)
        && supports(wgpu::TextureFormat::R32Float, storage_usages, false)
        && supports(wgpu::TextureFormat::Rg32Float, storage_usages, false)
        && supports(wgpu::TextureFormat::Rg32Sint, storage_usages, false)
    {
        Offer::Offered
    } else {
        Offer::Unsupported
    }
}

fn checked<T>(device: &wgpu::Device, create: impl FnOnce() -> T) -> Result<T, String> {
    let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
    let memory = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let value = crate::crash::contain(create);
    let memory = pollster::block_on(memory.pop());
    let internal = pollster::block_on(internal.pop());
    let validation = pollster::block_on(validation.pop());
    if let Some(error) = memory.or(internal).or(validation) {
        return Err(error.to_string());
    }
    value
}

/// This frame's camera, for the interpolation.
pub struct Camera {
    /// The world's projection this frame (with TAA's jitter) and without the jitter.
    pub jittered: Mat4,
    pub view_proj: Mat4,
    pub depth: wgpu::TextureView,
    pub render_size: [u32; 2],
    pub jitter: [f32; 2],
    /// This frame's unjittered clip space to the previous frame's, `None` without one.
    pub reproject: Option<Mat4>,
    pub near: f32,
    pub far: f32,
    pub fov_y: f32,
}

impl FrameGen {
    pub fn new() -> Self {
        Self {
            on: false,
            paused: false,
            gpu: None,
            presenter: None,
            last: None,
            interval: Duration::from_millis(16),
            previous: None,
            hand: Vec::new(),
            hand_view: Mat4::IDENTITY,
            offscreen_generated: None,
            motion: None,
            real: 0,
            made: 0,
            shown_since: Instant::now(),
            made_share: None,
        }
    }

    /// Ends frame generation's frames and present thread: before the surface is
    /// reconfigured or the renderer acquires from it itself.
    pub fn stop(&mut self) {
        self.presenter = None;
        self.made_share = None;
        (self.real, self.made) = (0, 0);
        self.last = None;
        self.previous = None;
        self.hand.clear();
        if let Some(motion) = &mut self.motion {
            motion.reset();
        }
        if let Some(gpu) = &mut self.gpu {
            gpu.reset = true;
        }
    }

    pub fn disable_after_failure(&mut self) {
        self.stop();
        self.disable_interpolation_after_failure();
    }

    /// Stops interpolation but leaves the current presenter alive to show this frame normally.
    pub fn disable_interpolation_after_failure(&mut self) {
        self.gpu = None;
        self.motion = None;
        self.offscreen_generated = None;
        self.paused = true;
        self.previous = None;
        self.hand.clear();
        crate::graphics::offer_frame_generation(crate::graphics::FrameGenerationOffer::Failed);
    }

    /// Allocates every frame-generation resource before the swapchain presenter starts.
    pub fn prepare(
        &mut self,
        device: &wgpu::Device,
        atlas: &wgpu::TextureView,
        post: &super::world_post::Post,
        config: &wgpu::SurfaceConfiguration,
        render_size: [u32; 2],
    ) -> Result<(), String> {
        let size = [config.width, config.height];
        let limits = device.limits();
        let field_size = u64::from(render_size[0])
            .saturating_mul(u64::from(render_size[1]))
            .saturating_mul(4);
        if render_size
            .into_iter()
            .any(|dimension| dimension > limits.max_texture_dimension_2d)
            || field_size > u64::from(limits.max_storage_buffer_binding_size)
            || field_size > limits.max_buffer_size
        {
            return Err("the world's render size exceeds the frame-generation GPU limits".into());
        }
        let resize = self.gpu.as_ref().is_none_or(|gpu| gpu.size != size);
        if resize && self.gpu.is_some() {
            self.stop();
            self.gpu = None;
            self.motion = None;
        }
        let resize = self.gpu.as_ref().is_none_or(|gpu| gpu.size != size);
        let make_motion = self.motion.is_none();
        let linear_format = config.format.remove_srgb_suffix();
        let prepare_interpolation = self.gpu.as_ref().is_none_or(|gpu| {
            gpu.interpolation
                .needs_prepare(linear_format, render_size)
        });
        let resize_motion = self
            .motion
            .as_ref()
            .is_none_or(|motion| motion.needs_target(render_size));
        if !resize && !make_motion && !resize_motion && !prepare_interpolation {
            return Ok(());
        }
        let (gpu, motion) = checked(device, || {
            let mut gpu = resize.then(|| {
                let world = device
                    .create_texture(&wgpu::TextureDescriptor {
                        label: Some("Frame generation world"),
                        size: wgpu::Extent3d {
                            width: size[0],
                            height: size[1],
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: config.format.remove_srgb_suffix(),
                        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                            | wgpu::TextureUsages::TEXTURE_BINDING
                            | wgpu::TextureUsages::COPY_SRC,
                        view_formats: &[],
                    })
                    .create_view(&Default::default());
                let mut interpolation = interpolation::Interpolation::new(device, size);
                interpolation.prepare(device, linear_format, render_size);
                Gpu {
                    size,
                    flow: optical_flow::OpticalFlow::new(device, size),
                    world_group: post.bind(device, &world),
                    output_group: post.bind(device, interpolation.output()),
                    interpolation,
                    world,
                    reset: true,
                }
            });
            if let Some(gpu) = gpu.as_mut().or(self.gpu.as_mut()) {
                gpu.interpolation
                    .prepare(device, linear_format, render_size);
                gpu.reset |= prepare_interpolation;
            }
            let mut motion =
                make_motion.then(|| motion::ObjectMotion::new(device, atlas.clone()));
            if let Some(motion) = motion.as_mut().or(self.motion.as_mut()) {
                motion.prepare_target(device, render_size);
            }
            (gpu, motion)
        })?;
        if let Some(gpu) = gpu {
            self.gpu = Some(gpu);
        }
        if let Some(motion) = motion {
            self.motion = Some(motion);
        }
        Ok(())
    }

    /// The hand for the made frame, appended to `out`: each vertex halfway between where
    /// it was on screen last frame and where it is now (the hand swings and bobs on its
    /// own, so the world's interpolation can't move it), in this frame's space
    /// (`view`: this frame's bob and view). This frame's hand where the two differ in
    /// shape (another item, the first frame).
    pub fn halfway_hand(
        &mut self,
        hand: &[crate::mesher::Vertex],
        view: Mat4,
        out: &mut Vec<crate::mesher::Vertex>,
    ) {
        let same = self.hand.len() == hand.len()
            && self
                .hand
                .iter()
                .zip(hand)
                .all(|(a, b)| a.layer == b.layer && a.uv == b.uv);
        if same {
            let back = view.inverse();
            out.extend(self.hand.iter().zip(hand).map(|(before, now)| {
                let then = self.hand_view.transform_point3(before.pos.into());
                let mid = (then + view.transform_point3(now.pos.into())) * 0.5;
                crate::mesher::Vertex {
                    pos: back.transform_point3(mid).into(),
                    ..*now
                }
            }));
        } else {
            out.extend_from_slice(hand);
        }
        self.hand.clear();
        self.hand.extend_from_slice(hand);
        self.hand_view = view;
    }

    /// This frame's entity vertices (relative to `camera`) and the entity ids of their
    /// spans (`Frame::entity_motion`), for their own motion vectors; `atlas`: the
    /// entities' textures. Before `generate`, every frame.
    pub fn track_entities(
        &mut self,
        device: &wgpu::Device,
        entities: &[crate::mesher::Vertex],
        spans: &[(u32, u64)],
        camera: DVec3,
    ) -> Result<(), String> {
        checked(device, || {
            let motion = self.motion.as_mut().expect("prepare ran before tracking");
            motion.track(entities, spans, camera);
            motion.prepare_vertices(device);
        })?;
        Ok(())
    }

    /// This frame's unjittered clip space to the last frame's, from their `view_proj`s
    /// (relative to `camera`); `None` on the first frame.
    pub fn camera_motion(&mut self, view_proj: Mat4, camera: DVec3) -> Option<Mat4> {
        let current = view_proj.as_dmat4();
        let previous = self.previous.replace((current, camera));
        previous.map(|(p, pc)| super::world_post::reprojection(p, pc, current, camera).as_mat4())
    }

    /// Frames to draw the real and the made frame into, from the present thread's
    /// (started for this `config`'s surface) or, offscreen, the offscreen target and
    /// one of its own. `None` once the present thread failed or died: it is stopped and
    /// frame generation `paused`.
    pub fn frames(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        surface: Option<&Arc<wgpu::Surface<'static>>>,
        offscreen: Option<&wgpu::Texture>,
        window: &Arc<winit::window::Window>,
        config: &wgpu::SurfaceConfiguration,
    ) -> Option<(wgpu::Texture, wgpu::Texture)> {
        let Some(surface) = surface else {
            let result = checked(device, || {
                let real = offscreen.cloned().unwrap_or_else(|| frame(device, config));
                if self
                    .offscreen_generated
                    .as_ref()
                    .is_none_or(|t| t.size() != real.size())
                {
                    self.offscreen_generated = Some(frame(device, config));
                }
                (real, self.offscreen_generated.clone().expect("made above"))
            });
            return match result {
                Ok(frames) => Some(frames),
                Err(error) => {
                    log::error!("Frame generation disabled: {error}");
                    self.disable_after_failure();
                    None
                }
            };
        };
        if self.presenter.as_ref().is_some_and(|p| p.config != *config) {
            self.presenter = None;
        }
        if self.presenter.is_none() {
            let started = checked(device, || {
                Presenter::start(device, queue, surface.clone(), window.clone(), config)
            });
            match started {
                Ok(Ok(presenter)) => self.presenter = Some(presenter),
                Ok(Err(error)) | Err(error) => {
                    log::error!("Frame generation disabled: {error}");
                    self.disable_after_failure();
                    return None;
                }
            }
        }
        let presenter = self.presenter.as_ref().expect("started above");
        // A closed channel: the thread died.
        let pair = if presenter.failed() {
            None
        } else {
            presenter.free.recv().ok().zip(presenter.free.recv().ok())
        };
        if pair.is_none() {
            log::error!("Frame generation disabled: its presentation thread stopped");
            self.disable_after_failure();
        }
        pair
    }

    /// The world's target at the screen's size this frame, where `Post::finish` draws.
    pub fn world(&self) -> wgpu::TextureView {
        self.gpu.as_ref().expect("prepare ran this frame").world.clone()
    }

    /// Copy the world (`world`) onto `screen` for the real frame, and draw the made
    /// frame's world onto `generated`. Returns false when there is no made frame (the
    /// first after a reset): `generated` then holds this frame's world too.
    #[allow(clippy::too_many_arguments)]
    pub fn generate(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        post: &super::world_post::Post,
        screen: &wgpu::TextureView,
        generated: &wgpu::TextureView,
        camera: &Camera,
    ) -> bool {
        let gpu = self.gpu.as_mut().expect("world() ran this frame");
        post.finish_with(encoder, screen, &gpu.world_group, None);
        let reset = gpu.reset || camera.reproject.is_none();
        let reproject = camera.reproject.unwrap_or(Mat4::IDENTITY);
        let object_motion = self
            .motion
            .as_mut()
            .expect("track_entities() ran this frame")
            .draw(
                device,
                queue,
                encoder,
                &camera.depth,
                camera.jittered,
                camera.view_proj,
                reproject * camera.view_proj,
            );
        gpu.flow.dispatch(device, queue, encoder, &gpu.world, reset);
        gpu.interpolation.dispatch(
            device,
            queue,
            encoder,
            &interpolation::Inputs {
                color: &gpu.world,
                depth: &camera.depth,
                render_size: camera.render_size,
                jitter: camera.jitter,
                reproject,
                object_motion: &object_motion,
                near: camera.near,
                far: camera.far,
                fov_y: camera.fov_y,
                reset,
                flow_vectors: gpu.flow.vectors(),
                scene_change: gpu.flow.scene_change(),
            },
        );
        gpu.reset = false;
        if debug() == Some("motion") {
            post.finish_with(encoder, generated, &post.bind(device, &object_motion), None);
            return true;
        }
        if reset {
            post.finish_with(encoder, generated, &gpu.world_group, None);
        } else {
            post.finish_with(encoder, generated, &gpu.output_group, None);
        }
        !reset
    }

    /// Hand this frame's pair to the present thread, after the frame's submission: the
    /// made frame (when `made`) goes first.
    pub fn present(&mut self, real: wgpu::Texture, generated: wgpu::Texture, made: bool) {
        let now = Instant::now();
        if let Some(last) = self.last {
            // A real frame's time, smoothed: the made frame shows for half of it.
            let dt = (now - last).min(Duration::from_millis(250));
            self.interval = self.interval.mul_f32(0.9) + dt.mul_f32(0.1);
        }
        self.last = Some(now);
        self.real += 1;
        self.made += u32::from(made && !generated_only());
        if now - self.shown_since >= Duration::from_millis(500) {
            self.made_share = Some(self.made as f32 / self.real as f32);
            (self.real, self.made, self.shown_since) = (0, 0, now);
        }
        let Some(send) = self.presenter.as_ref().and_then(|p| p.send.as_ref()) else {
            return;
        };
        let pair = if generated_only() {
            Pair {
                first: None,
                second: generated,
                spare: Some(real),
                interval: self.interval,
            }
        } else if made {
            Pair {
                first: Some(generated),
                second: real,
                spare: None,
                interval: self.interval,
            }
        } else {
            Pair {
                first: None,
                second: real,
                spare: Some(generated),
                interval: self.interval,
            }
        };
        let _ = send.send(pair);
    }
}

/// A frame to draw into, like the swapchain's.
fn frame(device: &wgpu::Device, config: &wgpu::SurfaceConfiguration) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("Frame generation frame"),
        size: wgpu::Extent3d {
            width: config.width,
            height: config.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: config.format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST,
        view_formats: &config.view_formats,
    })
}

/// One real frame's frames for the present thread: `first` (the made frame) now,
/// `second` (the real one) half an `interval` later; `spare` goes straight back.
struct Pair {
    first: Option<wgpu::Texture>,
    second: wgpu::Texture,
    spare: Option<wgpu::Texture>,
    interval: Duration,
}

/// The thread that copies frames to the swapchain and presents them on time.
struct Presenter {
    config: wgpu::SurfaceConfiguration,
    send: Option<mpsc::SyncSender<Pair>>,
    free: mpsc::Receiver<wgpu::Texture>,
    /// The surface gave something other than a frame: the renderer takes it back.
    failed: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Presenter {
    fn start(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        surface: Arc<wgpu::Surface<'static>>,
        window: Arc<winit::window::Window>,
        config: &wgpu::SurfaceConfiguration,
    ) -> Result<Self, String> {
        // One pair waiting at most: the renderer then waits as for a swapchain image.
        let (send, receive) = mpsc::sync_channel::<Pair>(1);
        let (give, free) = mpsc::channel();
        let frames: Vec<_> = (0..FRAMES).map(|_| frame(device, config)).collect();
        for texture in frames {
            give.send(texture)
                .map_err(|_| "frame presenter stopped before startup".to_owned())?;
        }
        let (device, queue) = (device.clone(), queue.clone());
        let vsync = config.present_mode == wgpu::PresentMode::Fifo;
        let failed = Arc::new(AtomicBool::new(false));
        let failed_here = failed.clone();
        let thread = thread::Builder::new()
            .name("Frame generation present".into())
            .spawn(move || {
                let show = |texture: &wgpu::Texture| {
                    if failed_here.load(Ordering::Relaxed) {
                        return;
                    }
                    // Anything but a frame (outdated, lost, occluded...): the renderer
                    // stops this thread and acquires itself, handling it as it does
                    // without frame generation. A suboptimal frame still shows.
                    let target = match surface.get_current_texture() {
                        wgpu::CurrentSurfaceTexture::Success(t) => t,
                        wgpu::CurrentSurfaceTexture::Suboptimal(t) => {
                            failed_here.store(true, Ordering::Relaxed);
                            t
                        }
                        _ => {
                            failed_here.store(true, Ordering::Relaxed);
                            return;
                        }
                    };
                    let mut encoder = device.create_command_encoder(&Default::default());
                    encoder.copy_texture_to_texture(
                        texture.as_image_copy(),
                        target.texture.as_image_copy(),
                        target.texture.size(),
                    );
                    queue.submit([encoder.finish()]);
                    if vsync {
                        window.pre_present_notify();
                    }
                    queue.present(target);
                };
                while let Ok(pair) = receive.recv() {
                    if let Some(first) = pair.first {
                        let shown = Instant::now();
                        show(&first);
                        let _ = give.send(first);
                        // ponytail: sleep pacing; a spin for the last half millisecond
                        // if it shows uneven on some systems.
                        let due = shown + pair.interval / 2;
                        if let Some(wait) = due.checked_duration_since(Instant::now()) {
                            thread::sleep(wait);
                        }
                    }
                    show(&pair.second);
                    let _ = give.send(pair.second);
                    if let Some(spare) = pair.spare {
                        let _ = give.send(spare);
                    }
                }
            })
            .map_err(|error| error.to_string())?;
        Ok(Self {
            config: config.clone(),
            send: Some(send),
            free,
            failed,
            thread: Some(thread),
        })
    }

    /// The surface failed it or the thread died (a panic).
    fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed) || self.thread.as_ref().is_none_or(|t| t.is_finished())
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        self.send = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesher::Vertex;
    use glam::Vec3;

    fn vertex(pos: Vec3) -> Vertex {
        Vertex {
            pos: pos.into(),
            ..bytemuck::Zeroable::zeroed()
        }
    }

    /// A swing lands halfway; a hand still on screen while the camera turns stays still;
    /// another item shows as it is.
    #[test]
    fn the_made_frame_s_hand_is_halfway_on_screen() {
        let mut fg = FrameGen::new();
        let mut out = Vec::new();
        fg.halfway_hand(
            &[vertex(Vec3::new(0.0, 0.0, -1.0))],
            Mat4::IDENTITY,
            &mut out,
        );
        fg.halfway_hand(
            &[vertex(Vec3::new(0.4, 0.0, -1.0))],
            Mat4::IDENTITY,
            &mut out,
        );
        assert!((Vec3::from(out[1].pos) - Vec3::new(0.2, 0.0, -1.0)).length() < 1e-6);
        // The camera turned: the vertex turned with it, the same on screen.
        let turned = Mat4::from_rotation_y(0.3);
        let on_screen = Vec3::new(0.4, 0.0, -1.0);
        let pos = turned.inverse().transform_point3(on_screen);
        fg.halfway_hand(&[vertex(pos)], turned, &mut out);
        assert!((Vec3::from(out[2].pos) - pos).length() < 1e-6);
        let mut other = vertex(Vec3::ZERO);
        other.uv = [0.5, 0.5];
        fg.halfway_hand(&[other], turned, &mut out);
        assert_eq!(out[3].pos, [0.0; 3]);
    }
}
