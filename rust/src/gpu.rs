//! GPU scorer: uploads candidate scanlines, runs score.wgsl, reads back
//! each candidate's color and exact squared-error change.

use crate::constraints::Rules;
use crate::core::Metric;
use bytemuck::{Pod, Zeroable};
use rayon::prelude::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use wgpu::util::DeviceExt;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug)]
pub struct GpuSpan {
    pub y: u32,
    pub x1: u32,
    pub alpha: u32,
    pub start: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug)]
pub struct GpuDesc {
    pub span_offset: u32,
    pub span_count: u32,
    pub pixel_count: u32,
    pub alpha: u32,
}

/// One candidate for the GPU-drawing path (raster_score.wgsl). `kind` is
/// the shape mode number; `p` holds the shape's numbers (layout per kind is
/// described in raster_score.wgsl).
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default)]
pub struct GpuCand {
    pub kind: u32,
    pub alpha: u32,
    pub y0: i32,
    pub y1: i32,
    pub p: [f32; 12],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug)]
pub struct GpuResult {
    pub r: u32,
    pub g: u32,
    pub b: u32,
    pub hi: i32,
    pub lo: i32,
    _pad: [u32; 3],
}

impl GpuResult {
    /// Change in the squared-error total if this candidate were drawn.
    pub fn delta(&self) -> i64 {
        self.hi as i64 * 65536 + self.lo as i64
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Params {
    width: u32,
    height: u32,
    count: u32,
    nx: u32,
}

/// One hill-climbing chain of the GPU search (search.wgsl `Chain`).
/// `s` is the shape as search.wgsl stores it (see the top of that file).
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default)]
pub struct GpuChain {
    pub s: [i32; 12],
    pub e_hi: i32,
    pub e_lo: u32,
    pub age: u32,
    pub rounds: u32,
}

impl GpuChain {
    /// Change in the error total if this chain's shape were drawn.
    pub fn energy(&self) -> i64 {
        self.e_hi as i64 * 65536 + self.e_lo as i64
    }
}

/// What one GPU search step looks for (search.wgsl `SearchParams`).
#[derive(Clone, Copy, Debug)]
pub struct SearchJob {
    pub seed: u64,
    pub mode: u32,
    /// 0 = start at 128 and change it while climbing.
    pub alpha: u32,
    pub chains: u32,
    pub random: u32,
    pub k: u32,
    pub max_age: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct SearchParams {
    seed_lo: u32,
    seed_hi: u32,
    mode: u32,
    alpha: u32,
    chains: u32,
    random: u32,
    k: u32,
    max_age: u32,
    width: i32,
    height: i32,
    row: u32,
    _pad: u32,
}

/// The creative rules for the GPU search (search.wgsl `RuleParams`), made
/// by `Rules::gpu_params`. All zero = no rules.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug)]
pub struct GpuRules {
    pub on: u32,
    /// 0 free, 1 fixed, 2 toward, 3 around.
    pub angle: u32,
    pub grid: i32,
    pub mask: u32,
    pub angle_img: f32,
    pub angle_step: f32,
    pub px: f32,
    pub py: f32,
    pub min_px: f32,
    pub max_px: f32,
    pub min_ratio: f32,
    pub max_ratio: f32,
    pub detail: u32,
    pub small: f32,
    pub big: f32,
    pub allowed: u32,
    pub allowed_off: u32,
    pub detail_off: u32,
    pub _pad: [u32; 2],
}

const SEARCH_STATE_BYTES: u64 = 48;

/// The programs of search.wgsl and the layout of their shared bind group.
struct SearchPipes {
    layout: wgpu::BindGroupLayout,
    gen_random: wgpu::ComputePipeline,
    pick_random: wgpu::ComputePipeline,
    mutate: wgpu::ComputePipeline,
    select: wgpu::ComputePipeline,
}

/// Buffers of the GPU search, made when first needed and grown on demand.
struct SearchBufs {
    sparams: wgpu::Buffer,
    /// `Params` for scoring the random candidates and the climb candidates.
    params_random: wgpu::Buffer,
    params_climb: wgpu::Buffer,
    chains: wgpu::Buffer,
    // Only used through the bind groups; kept here to show what they hold.
    #[allow(dead_code)]
    states: wgpu::Buffer,
    #[allow(dead_code)]
    cands: wgpu::Buffer,
    #[allow(dead_code)]
    results: wgpu::Buffer,
    readback: wgpu::Buffer,
    /// `GpuRules`, and the mask and detail area (`Rules::gpu_data`).
    rules: wgpu::Buffer,
    rule_data: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    score_random: wgpu::BindGroup,
    score_climb: wgpu::BindGroup,
    /// Room for this many chains, candidates and rule data words.
    chain_cap: u64,
    cand_cap: u64,
    rule_cap: u64,
}

const MAX_GROUPS_X: u32 = 65535;

/// Workgroups for `n` workgroups' worth of work, as (x, y) under the x limit.
fn groups_2d(n: u32) -> (u32, u32) {
    if n <= MAX_GROUPS_X {
        (n.max(1), 1)
    } else {
        (MAX_GROUPS_X, n.div_ceil(MAX_GROUPS_X))
    }
}

/// Wait for the GPU and read the first `bytes` of a mappable buffer.
fn map_read(device: &wgpu::Device, buf: &wgpu::Buffer, bytes: u64) -> Vec<u8> {
    let slice = buf.slice(0..bytes);
    let done = Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    slice.map_async(wgpu::MapMode::Read, move |r| {
        r.expect("GPU readback failed");
        flag.store(true, Ordering::Release);
    });
    // Keep asking instead of sleeping until the GPU is done. A climb
    // round is a tiny GPU job, and a sleeping thread wakes up late and
    // on a slowed-down CPU core; asking in a loop is clearly faster.
    while !done.load(Ordering::Acquire) {
        device.poll(wgpu::PollType::Poll).expect("GPU poll failed");
        std::hint::spin_loop();
    }
    let out = slice.get_mapped_range().expect("GPU readback map failed").to_vec();
    buf.unmap();
    out
}

/// A raw pointer that may be shared across rayon threads.
#[derive(Clone, Copy)]
struct SendPtr(*mut u8);
unsafe impl Send for SendPtr {}
unsafe impl Sync for SendPtr {}
impl SendPtr {
    fn get(self) -> *mut u8 {
        self.0
    }
}

/// One set of per-batch buffers. Two slots let the CPU prepare one batch
/// while the GPU scores the other.
struct Slot {
    params: wgpu::Buffer,
    spans: wgpu::Buffer,
    descs: wgpu::Buffer,
    cands: wgpu::Buffer,
    results: wgpu::Buffer,
    readback: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    raster_bind_group: wgpu::BindGroup,
    count: usize,
    pending: Option<wgpu::SubmissionIndex>,
}

pub const SLOTS: usize = 2;

pub struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    raster_pipeline: wgpu::ComputePipeline,
    raster_layout: wgpu::BindGroupLayout,
    /// Builds `prefix` from `target` and `current` (prefix.wgsl).
    prefix_pipeline: wgpu::ComputePipeline,
    prefix_bind_group: wgpu::BindGroup,
    /// Running sums per row, used by raster_score.wgsl for the color sums.
    prefix: wgpu::Buffer,
    target: wgpu::Buffer,
    current: wgpu::Buffer,
    slots: Vec<Slot>,
    search_pipes: SearchPipes,
    search_bufs: Option<SearchBufs>,
    /// The rules whose mask and detail area are in `rule_data` now.
    rule_src: Option<Rules>,
    width: u32,
    height: u32,
    pub adapter_name: String,
}

fn storage(device: &wgpu::Device, label: &str, size: u64, extra: wgpu::BufferUsages) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: size.max(16),
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | extra,
        mapped_at_creation: false,
    })
}

/// One wgpu instance for the whole run. When the last instance closes, the
/// Vulkan loader unloads the NVIDIA driver, and loading it again in the same
/// process can fail ("libnvidia-tls.so: cannot allocate memory in static TLS
/// block"). Then only the software GPU was left: the GUI went slow after a
/// few restarts. Keeping this one instance alive keeps the driver loaded.
fn instance() -> &'static wgpu::Instance {
    static INSTANCE: std::sync::OnceLock<wgpu::Instance> = std::sync::OnceLock::new();
    INSTANCE.get_or_init(|| {
        wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::PRIMARY,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        })
    })
}

/// Opens the graphics card. A software GPU (llvmpipe, `DeviceType::Cpu`) is
/// never used: it is so slow that the program only seems to hang, and
/// wgpu would pick it without a word when the real card does not answer.
/// Right after a GPU fault the driver can refuse a new device for a short
/// time ("Parent device is lost"), so a failed open is tried again.
fn open_device() -> Result<(wgpu::Adapter, wgpu::Device, wgpu::Queue), String> {
    let mut last = String::new();
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(1000));
        }
        let instance = instance();
        let rank = |t: wgpu::DeviceType| match t {
            wgpu::DeviceType::DiscreteGpu => 0,
            wgpu::DeviceType::IntegratedGpu => 1,
            wgpu::DeviceType::VirtualGpu => 2,
            _ => 3,
        };
        let mut adapters: Vec<wgpu::Adapter> = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::PRIMARY))
            .into_iter()
            .filter(|a| a.get_info().device_type != wgpu::DeviceType::Cpu)
            .collect();
        adapters.sort_by_key(|a| rank(a.get_info().device_type));
        let Some(adapter) = adapters.into_iter().next() else {
            last = "no graphics card found (only a software GPU, which is far too slow). Close the program and start it again.".to_string();
            continue;
        };
        match pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("primitive"),
            required_limits: adapter.limits(),
            ..Default::default()
        })) {
            Ok((device, queue)) => return Ok((adapter, device, queue)),
            Err(e) => last = format!("could not open GPU device: {e}"),
        }
    }
    Err(last)
}

impl Gpu {
    pub fn new(target: &[u8], current: &[u8], width: u32, height: u32, metric: Metric) -> Result<Gpu, String> {
        // common.wgsl reads PLAIN to pick how a gap is counted.
        let head = format!("const PLAIN: bool = {};\n{}", metric == Metric::Plain, include_str!("common.wgsl"));
        let (adapter, device, queue) = open_device()?;
        let adapter_name = format!("{} ({:?})", adapter.get_info().name, adapter.get_info().backend);

        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("score"),
            source: wgpu::ShaderSource::Wgsl(format!("{head}{}", include_str!("score.wgsl")).into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("score"),
            layout: None,
            module: &module,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            cache: None,
        });
        let layout = pipeline.get_bind_group_layout(0);
        // wgpu normally adds a counter to every shader loop so that no loop
        // can run forever. For raster_score.wgsl that counter cost 15-40 % of
        // the run time in most shape modes, so it is turned off here for this
        // shader only. Bounds checks on buffer and array reads stay on.
        let mut checks = wgpu::ShaderRuntimeChecks::checked();
        checks.force_loop_bounding = false;
        // SAFETY: every loop in raster_score.wgsl and common.wgsl ends for any
        // contents of a GpuCand (NaN, infinite or huge numbers, any y0 and
        // y1): rows are clamped to the image in main(), columns are walked in
        // image columns, and the curve's piece count is clamped to 128. Any
        // new or changed loop there must have a bound that does not depend on
        // unchecked candidate data.
        let raster_module = unsafe {
            device.create_shader_module_trusted(
                wgpu::ShaderModuleDescriptor {
                    label: Some("raster_score"),
                    source: wgpu::ShaderSource::Wgsl(format!("{head}{}", include_str!("raster_score.wgsl")).into()),
                },
                checks,
            )
        };
        let raster_pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("raster_score"),
            layout: None,
            module: &raster_module,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            cache: None,
        });
        let raster_layout = raster_pipeline.get_bind_group_layout(0);

        let search_pipes = Self::make_search_pipes(&device);

        let target_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("target"),
            contents: target,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        });
        let current_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("current"),
            contents: current,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        });
        let prefix = storage(&device, "prefix", (width as u64 + 1) * height as u64 * 24, wgpu::BufferUsages::empty());
        let prefix_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("prefix"),
            source: wgpu::ShaderSource::Wgsl(include_str!("prefix.wgsl").into()),
        });
        let prefix_pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("prefix"),
            layout: None,
            module: &prefix_module,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            cache: None,
        });
        let size_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("size"),
            contents: bytemuck::bytes_of(&Params { width, height, count: 0, nx: 0 }),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let prefix_bind_group = {
            let bufs = [&size_buf, &target_buf, &current_buf, &prefix];
            let entries: Vec<wgpu::BindGroupEntry> = bufs
                .iter()
                .enumerate()
                .map(|(i, b)| wgpu::BindGroupEntry { binding: i as u32, resource: b.as_entire_binding() })
                .collect();
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("prefix"),
                layout: &prefix_pipeline.get_bind_group_layout(0),
                entries: &entries,
            })
        };
        let slots = (0..SLOTS)
            .map(|_| {
                let params = device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("params"),
                    size: std::mem::size_of::<Params>() as u64,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                let spans = storage(&device, "spans", 1 << 20, wgpu::BufferUsages::empty());
                let descs = storage(&device, "descs", 1 << 16, wgpu::BufferUsages::empty());
                let cands = storage(&device, "cands", 1 << 20, wgpu::BufferUsages::empty());
                let results = storage(&device, "results", 1 << 17, wgpu::BufferUsages::COPY_SRC);
                let readback = device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("readback"),
                    size: 1 << 17,
                    usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                let bind_group =
                    Self::make_bind_group(&device, &layout, &params, &target_buf, &current_buf, &spans, &descs, &results);
                let raster_bind_group =
                    Self::make_raster_bind_group(&device, &raster_layout, &params, &target_buf, &current_buf, &cands, &results, &prefix);
                Slot {
                    params,
                    spans,
                    descs,
                    cands,
                    results,
                    readback,
                    bind_group,
                    raster_bind_group,
                    count: 0,
                    pending: None,
                }
            })
            .collect();
        let gpu = Gpu {
            device,
            queue,
            pipeline,
            layout,
            raster_pipeline,
            raster_layout,
            prefix_pipeline,
            prefix_bind_group,
            prefix,
            target: target_buf,
            current: current_buf,
            slots,
            search_pipes,
            search_bufs: None,
            rule_src: None,
            width,
            height,
            adapter_name,
        };
        gpu.update_prefix();
        Ok(gpu)
    }

    /// Rebuild the running-sum table from the current canvas on the GPU.
    fn update_prefix(&self) {
        let mut enc = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("prefix") });
        {
            let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("prefix"), timestamp_writes: None });
            pass.set_pipeline(&self.prefix_pipeline);
            pass.set_bind_group(0, &self.prefix_bind_group, &[]);
            pass.dispatch_workgroups(self.height.div_ceil(64), 1, 1);
        }
        self.queue.submit(Some(enc.finish()));
    }

    #[allow(clippy::too_many_arguments)]
    fn make_bind_group(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        params: &wgpu::Buffer,
        target: &wgpu::Buffer,
        current: &wgpu::Buffer,
        spans: &wgpu::Buffer,
        descs: &wgpu::Buffer,
        results: &wgpu::Buffer,
    ) -> wgpu::BindGroup {
        let bufs = [params, target, current, descs, spans, results];
        let entries: Vec<wgpu::BindGroupEntry> = bufs
            .iter()
            .enumerate()
            .map(|(i, b)| wgpu::BindGroupEntry { binding: i as u32, resource: b.as_entire_binding() })
            .collect();
        device.create_bind_group(&wgpu::BindGroupDescriptor { label: Some("score"), layout, entries: &entries })
    }

    #[allow(clippy::too_many_arguments)]
    fn make_raster_bind_group(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        params: &wgpu::Buffer,
        target: &wgpu::Buffer,
        current: &wgpu::Buffer,
        cands: &wgpu::Buffer,
        results: &wgpu::Buffer,
        prefix: &wgpu::Buffer,
    ) -> wgpu::BindGroup {
        let bufs = [params, target, current, cands, results, prefix];
        let entries: Vec<wgpu::BindGroupEntry> = bufs
            .iter()
            .enumerate()
            .map(|(i, b)| wgpu::BindGroupEntry { binding: i as u32, resource: b.as_entire_binding() })
            .collect();
        device.create_bind_group(&wgpu::BindGroupDescriptor { label: Some("raster_score"), layout, entries: &entries })
    }

    /// Replace the GPU copies of the target picture and the current canvas
    /// (same size as before), for the next frame of a video.
    pub fn set_target(&self, target: &[u8], current: &[u8]) {
        assert_eq!(target.len() as u64, self.width as u64 * self.height as u64 * 4, "target size changed");
        self.queue.write_buffer(&self.target, 0, target);
        self.set_current(current);
    }

    /// Replace the GPU copy of the current canvas.
    pub fn set_current(&self, current: &[u8]) {
        self.queue.write_buffer(&self.current, 0, current);
        self.update_prefix();
    }

    fn ensure_capacity(&mut self, slot: usize, span_bytes: u64, desc_bytes: u64, cand_bytes: u64, result_bytes: u64) {
        let device = &self.device;
        let sl = &mut self.slots[slot];
        let mut changed = false;
        if span_bytes > sl.spans.size() {
            sl.spans = storage(device, "spans", span_bytes.next_power_of_two(), wgpu::BufferUsages::empty());
            changed = true;
        }
        if desc_bytes > sl.descs.size() {
            sl.descs = storage(device, "descs", desc_bytes.next_power_of_two(), wgpu::BufferUsages::empty());
            changed = true;
        }
        if cand_bytes > sl.cands.size() {
            sl.cands = storage(device, "cands", cand_bytes.next_power_of_two(), wgpu::BufferUsages::empty());
            changed = true;
        }
        if result_bytes > sl.results.size() {
            let size = result_bytes.next_power_of_two();
            sl.results = storage(device, "results", size, wgpu::BufferUsages::COPY_SRC);
            sl.readback = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("readback"),
                size,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            changed = true;
        }
        if changed {
            sl.bind_group = Self::make_bind_group(
                device,
                &self.layout,
                &sl.params,
                &self.target,
                &self.current,
                &sl.spans,
                &sl.descs,
                &sl.results,
            );
            sl.raster_bind_group = Self::make_raster_bind_group(
                device,
                &self.raster_layout,
                &sl.params,
                &self.target,
                &self.current,
                &sl.cands,
                &sl.results,
                &self.prefix,
            );
        }
    }

    /// Start scoring a batch in `slot`. `descs[i]` points into `spans`.
    /// Call `collect` on the same slot to get the results.
    /// The spans arrive as chunks (one per CPU task, in order); `descs`
    /// offsets index into their concatenation. The chunks are copied into
    /// the GPU upload area in parallel.
    pub fn submit(&mut self, slot: usize, span_chunks: &[Vec<GpuSpan>], descs: &[GpuDesc]) {
        assert!(self.slots[slot].pending.is_none() && self.slots[slot].count == 0, "slot busy");
        if descs.is_empty() {
            return;
        }
        let count = descs.len() as u32;
        let total_spans: usize = span_chunks.iter().map(|c| c.len()).sum();
        let span_bytes = (total_spans * std::mem::size_of::<GpuSpan>()) as u64;
        let desc_bytes = std::mem::size_of_val(descs) as u64;
        let result_bytes = (descs.len() * std::mem::size_of::<GpuResult>()) as u64;
        self.ensure_capacity(slot, span_bytes, desc_bytes, 0, result_bytes);
        let sl = &mut self.slots[slot];

        let (gx, gy) = if count <= MAX_GROUPS_X { (count, 1) } else { (MAX_GROUPS_X, count.div_ceil(MAX_GROUPS_X)) };
        let params = Params { width: self.width, height: self.height, count, nx: gx };
        self.queue.write_buffer(&sl.params, 0, bytemuck::bytes_of(&params));
        if span_bytes > 0 {
            let mut view = self
                .queue
                .write_buffer_with(&sl.spans, 0, wgpu::BufferSize::new(span_bytes).unwrap())
                .expect("GPU span upload failed");
            let mut whole = view.slice(..);
            let base = SendPtr(whole.as_raw_element_ptr().as_ptr());
            let mut offsets = Vec::with_capacity(span_chunks.len());
            let mut off = 0usize;
            for c in span_chunks {
                offsets.push(off);
                off += std::mem::size_of_val(c.as_slice());
            }
            span_chunks.par_iter().zip(offsets.par_iter()).for_each(|(c, &off)| {
                let src: &[u8] = bytemuck::cast_slice(c);
                // SAFETY: each chunk writes its own non-overlapping range
                // inside the `span_bytes`-long staging area; nothing reads it.
                unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), base.get().add(off), src.len()) };
            });
        }
        self.queue.write_buffer(&sl.descs, 0, bytemuck::cast_slice(descs));

        let mut enc = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("score") });
        {
            let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("score"), timestamp_writes: None });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &sl.bind_group, &[]);
            pass.dispatch_workgroups(gx, gy, 1);
        }
        enc.copy_buffer_to_buffer(&sl.results, 0, &sl.readback, 0, result_bytes);
        sl.pending = Some(self.queue.submit(Some(enc.finish())));
        sl.count = descs.len();
    }

    /// Start scoring a batch of shape records in `slot` with the GPU-drawing
    /// program. Call `collect` on the same slot to get the results.
    pub fn submit_cands(&mut self, slot: usize, cands: &[GpuCand]) {
        assert!(self.slots[slot].pending.is_none() && self.slots[slot].count == 0, "slot busy");
        if cands.is_empty() {
            return;
        }
        let count = cands.len() as u32;
        let cand_bytes = std::mem::size_of_val(cands) as u64;
        let result_bytes = (cands.len() * std::mem::size_of::<GpuResult>()) as u64;
        self.ensure_capacity(slot, 0, 0, cand_bytes, result_bytes);
        let sl = &mut self.slots[slot];
        let (gx, gy) = if count <= MAX_GROUPS_X { (count, 1) } else { (MAX_GROUPS_X, count.div_ceil(MAX_GROUPS_X)) };
        let params = Params { width: self.width, height: self.height, count, nx: gx };
        self.queue.write_buffer(&sl.params, 0, bytemuck::bytes_of(&params));
        self.queue.write_buffer(&sl.cands, 0, bytemuck::cast_slice(cands));
        let mut enc = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("raster_score") });
        {
            let mut pass =
                enc.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("raster_score"), timestamp_writes: None });
            pass.set_pipeline(&self.raster_pipeline);
            pass.set_bind_group(0, &sl.raster_bind_group, &[]);
            pass.dispatch_workgroups(gx, gy, 1);
        }
        enc.copy_buffer_to_buffer(&sl.results, 0, &sl.readback, 0, result_bytes);
        sl.pending = Some(self.queue.submit(Some(enc.finish())));
        sl.count = cands.len();
    }

    /// Wait for the batch in `slot` and return its results.
    pub fn collect(&mut self, slot: usize) -> Vec<GpuResult> {
        let sl = &mut self.slots[slot];
        if sl.pending.take().is_none() {
            return Vec::new();
        };
        let bytes = (sl.count * std::mem::size_of::<GpuResult>()) as u64;
        sl.count = 0;
        let data = map_read(&self.device, &sl.readback, bytes);
        bytemuck::cast_slice::<u8, GpuResult>(&data).to_vec()
    }


    fn make_search_pipes(device: &wgpu::Device) -> SearchPipes {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("search"),
            source: wgpu::ShaderSource::Wgsl(
                format!("{}{}", crate::shapes::sin_table_wgsl(), include_str!("search.wgsl")).into(),
            ),
        });
        let buf = |binding: u32, ty: wgpu::BufferBindingType| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer { ty, has_dynamic_offset: false, min_binding_size: None },
            count: None,
        };
        let rw = wgpu::BufferBindingType::Storage { read_only: false };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("search"),
            entries: &[
                buf(0, wgpu::BufferBindingType::Uniform),
                buf(1, rw),
                buf(2, rw),
                buf(3, rw),
                buf(4, wgpu::BufferBindingType::Storage { read_only: true }),
                buf(5, wgpu::BufferBindingType::Uniform),
                buf(6, wgpu::BufferBindingType::Storage { read_only: true }),
            ],
        });
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("search"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipe = |entry: &str| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&pl),
                module: &module,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: None,
            })
        };
        SearchPipes {
            gen_random: pipe("gen_random"),
            pick_random: pipe("pick_random"),
            mutate: pipe("mutate"),
            select: pipe("select_best"),
            layout,
        }
    }

    /// Make or grow the search buffers to hold `chains` chains, `cands`
    /// candidates per batch and `rule_words` words of rule data.
    fn ensure_search(&mut self, chains: u64, cands: u64, rule_words: u64) {
        if let Some(b) = &self.search_bufs {
            if b.chain_cap >= chains && b.cand_cap >= cands && b.rule_cap >= rule_words {
                return;
            }
        }
        let (old_chains, old_cands, old_rules) = self.search_bufs.as_ref().map_or((0, 0, 0), |b| (b.chain_cap, b.cand_cap, b.rule_cap));
        let chain_cap = chains.max(old_chains).next_power_of_two();
        let cand_cap = cands.max(old_cands).next_power_of_two();
        let rule_cap = rule_words.max(old_rules).max(4).next_power_of_two();
        // The new rule data buffer is empty.
        self.rule_src = None;
        let device = &self.device;
        let uniform = |label: &str, size: u64| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let chain_bytes = chain_cap * std::mem::size_of::<GpuChain>() as u64;
        let sparams = uniform("search params", std::mem::size_of::<SearchParams>() as u64);
        let params_random = uniform("params random", std::mem::size_of::<Params>() as u64);
        let params_climb = uniform("params climb", std::mem::size_of::<Params>() as u64);
        let chains_buf = storage(device, "chains", chain_bytes, wgpu::BufferUsages::COPY_SRC);
        let states = storage(device, "states", cand_cap * SEARCH_STATE_BYTES, wgpu::BufferUsages::empty());
        let cands_buf = storage(device, "search cands", cand_cap * std::mem::size_of::<GpuCand>() as u64, wgpu::BufferUsages::empty());
        let results = storage(device, "search results", cand_cap * std::mem::size_of::<GpuResult>() as u64, wgpu::BufferUsages::empty());
        let rules = uniform("rules", std::mem::size_of::<GpuRules>() as u64);
        let rule_data = storage(device, "rule data", rule_cap * 4, wgpu::BufferUsages::empty());
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("chains readback"),
            size: chain_bytes,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group = {
            let bufs = [&sparams, &chains_buf, &states, &cands_buf, &results, &rules, &rule_data];
            let entries: Vec<wgpu::BindGroupEntry> = bufs
                .iter()
                .enumerate()
                .map(|(i, b)| wgpu::BindGroupEntry { binding: i as u32, resource: b.as_entire_binding() })
                .collect();
            device.create_bind_group(&wgpu::BindGroupDescriptor { label: Some("search"), layout: &self.search_pipes.layout, entries: &entries })
        };
        let score = |params: &wgpu::Buffer| {
            Self::make_raster_bind_group(device, &self.raster_layout, params, &self.target, &self.current, &cands_buf, &results, &self.prefix)
        };
        let score_random = score(&params_random);
        let score_climb = score(&params_climb);
        self.search_bufs = Some(SearchBufs {
            sparams,
            params_random,
            params_climb,
            chains: chains_buf,
            states,
            cands: cands_buf,
            results,
            readback,
            rules,
            rule_data,
            bind_group,
            score_random,
            score_climb,
            chain_cap,
            cand_cap,
            rule_cap,
        });
    }

    /// Run part of one GPU search step (search.wgsl) and return the chains.
    /// `start` makes and scores the random candidates and starts the chains
    /// from them; then `rounds` hill-climb rounds follow. Call again with
    /// `start = false` while any chain is still live (`age < max_age`).
    /// The candidates follow `rules` (read when `start` is set). Waits for
    /// the GPU.
    pub fn search(&mut self, job: &SearchJob, start: bool, rounds: usize, rules: Option<&Rules>) -> Vec<GpuChain> {
        let n_random = job.chains as u64 * job.random as u64;
        let n_climb = job.chains as u64 * job.k as u64;
        let words = rules.map_or(0, |r| r.gpu_data_len()) as u64;
        self.ensure_search(job.chains as u64, n_random.max(n_climb), words);
        let b = self.search_bufs.as_ref().unwrap();
        if start {
            let gr = rules.map_or(GpuRules::zeroed(), |r| r.gpu_params());
            self.queue.write_buffer(&b.rules, 0, bytemuck::bytes_of(&gr));
            if let Some(r) = rules {
                if words > 0 && !self.rule_src.as_ref().is_some_and(|o| o.same_data(r)) {
                    self.queue.write_buffer(&b.rule_data, 0, bytemuck::cast_slice(&r.gpu_data()));
                    self.rule_src = Some(r.clone());
                }
            }
        }
        let p = &self.search_pipes;
        let row = MAX_GROUPS_X * 64;
        let sp = SearchParams {
            seed_lo: job.seed as u32,
            seed_hi: (job.seed >> 32) as u32,
            mode: job.mode,
            alpha: job.alpha,
            chains: job.chains,
            random: job.random,
            k: job.k,
            max_age: job.max_age,
            width: self.width as i32,
            height: self.height as i32,
            row,
            _pad: 0,
        };
        self.queue.write_buffer(&b.sparams, 0, bytemuck::bytes_of(&sp));
        let (rx, ry) = groups_2d(n_random as u32);
        let (cx, cy) = groups_2d(n_climb as u32);
        let pr = Params { width: self.width, height: self.height, count: n_random as u32, nx: rx };
        let pc = Params { width: self.width, height: self.height, count: n_climb as u32, nx: cx };
        self.queue.write_buffer(&b.params_random, 0, bytemuck::bytes_of(&pr));
        self.queue.write_buffer(&b.params_climb, 0, bytemuck::bytes_of(&pc));
        let threads = |n: u64| groups_2d((n as u32).div_ceil(64));

        let mut enc = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("search") });
        {
            let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("search"), timestamp_writes: None });
            let mut run = |pipe: &wgpu::ComputePipeline, bg: &wgpu::BindGroup, (x, y): (u32, u32)| {
                pass.set_pipeline(pipe);
                pass.set_bind_group(0, bg, &[]);
                pass.dispatch_workgroups(x, y, 1);
            };
            if start {
                run(&p.gen_random, &b.bind_group, threads(n_random));
                run(&self.raster_pipeline, &b.score_random, (rx, ry));
                run(&p.pick_random, &b.bind_group, threads(job.chains as u64));
            }
            for _ in 0..rounds {
                run(&p.mutate, &b.bind_group, threads(n_climb));
                run(&self.raster_pipeline, &b.score_climb, (cx, cy));
                run(&p.select, &b.bind_group, threads(job.chains as u64));
            }
        }
        let bytes = job.chains as u64 * std::mem::size_of::<GpuChain>() as u64;
        enc.copy_buffer_to_buffer(&b.chains, 0, &b.readback, 0, bytes);
        self.queue.submit(Some(enc.finish()));
        let data = map_read(&self.device, &b.readback, bytes);
        bytemuck::cast_slice::<u8, GpuChain>(&data).to_vec()
    }
}
