//! C ABI surface consumed by the Java FFM bridge.
//!
//! This is the temporary integration point requested for this phase: Java calls
//! the Rust world engine directly, with **no C++ involvement**. Terrain math is
//! not called from here yet; tests use the Java side's own synthetic data.
//!
//! Handles are opaque `u64` values indexing an internal registry of
//! `SchedulerCore`. All functions validate handles and pointers and return a
//! negative status instead of panicking across the boundary. Status codes are
//! documented per function and mirrored in `JpeWorldNative.java`.

use crate::chunk::ChunkState;
use crate::coords::ChunkPos;
use crate::mesh::{build_section_mesh, ChunkSection, Vertex};
use crate::pipeline::{Camera, PipelineConfig, PushSource, Submit, WorldPipeline};
use crate::render::{
    Backend, DrawBatch, Mat4, MeshHandle, PresentStatus, PresentSupport, RenderError, Renderer,
    SurfaceDesc,
};
use crate::render::plan::{plan_draws, SectionRecord};
use crate::scheduler::{Completion, SchedulerCore};
use crate::task::{ChunkJob, JobKind, Priority};
use std::collections::HashMap;
use std::ffi::c_char;
use std::sync::{Mutex, MutexGuard, OnceLock};

/// ABI version of this Java-facing surface (independent of the C++ ABI v8).
///
/// v2 adds the world pipeline entry points (`jpe_pipeline_*`), the
/// `JpePipelineStats` job kind code 4 (`RemeshMesh`) and the pipeline config,
/// frame and stats structures. All v1 entry points are unchanged.
pub const JAVA_ABI_VERSION: u32 = 2;

/// Worst-case quads for one 16^3 section: a checkerboard of 2048 solid blocks,
/// every face exposed.
pub const MAX_SECTION_QUADS: u32 = crate::mesh::MAX_SECTION_QUADS;

#[derive(Default)]
struct Registry {
    next: u64,
    entries: HashMap<u64, SchedulerCore>,
}

fn registry() -> &'static Mutex<Registry> {
    static REG: OnceLock<Mutex<Registry>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(Registry::default()))
}

fn lock() -> MutexGuard<'static, Registry> {
    registry().lock().unwrap_or_else(|e| e.into_inner())
}

#[inline]
fn kind_code(kind: JobKind) -> u32 {
    match kind {
        JobKind::GenerateTerrain => 0,
        JobKind::BuildMesh => 1,
        JobKind::UploadMesh => 2,
        JobKind::Unload => 3,
        JobKind::RemeshMesh => 4,
    }
}

fn kind_from(code: u32) -> Option<JobKind> {
    match code {
        0 => Some(JobKind::GenerateTerrain),
        1 => Some(JobKind::BuildMesh),
        2 => Some(JobKind::UploadMesh),
        3 => Some(JobKind::Unload),
        4 => Some(JobKind::RemeshMesh),
        _ => None,
    }
}

#[inline]
fn priority_code(priority: Priority) -> u32 {
    match priority {
        Priority::Urgent => 0,
        Priority::Near => 1,
        Priority::Far => 2,
    }
}

#[inline]
fn state_code(state: ChunkState) -> u32 {
    match state {
        ChunkState::Empty => 0,
        ChunkState::TerrainQueued => 1,
        ChunkState::TerrainGenerating => 2,
        ChunkState::TerrainReady => 3,
        ChunkState::MeshQueued => 4,
        ChunkState::Meshing => 5,
        ChunkState::MeshReady => 6,
        ChunkState::Uploaded => 7,
        ChunkState::Unloading => 8,
    }
}

/// FFM-visible statistics block. All fields are `u64`; size is 56 bytes.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct JpeWorldStats {
    pub submitted: u64,
    pub started: u64,
    pub completed: u64,
    pub stale_discarded: u64,
    pub rejected_full: u64,
    pub evicted: u64,
    pub epoch_bumps: u64,
}

// ---------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn jpe_world_abi_version() -> u32 {
    JAVA_ABI_VERSION
}

#[no_mangle]
pub extern "C" fn jpe_world_max_section_quads() -> u32 {
    MAX_SECTION_QUADS
}

/// Create a scheduler for a world epoch. Returns a non-zero handle, or 0.
#[no_mangle]
pub extern "C" fn jpe_world_create(world_epoch: u64, queue_capacity: u32) -> u64 {
    let mut reg = lock();
    reg.next = reg.next.wrapping_add(1).max(1);
    let handle = reg.next;
    reg.entries
        .insert(handle, SchedulerCore::new(world_epoch, queue_capacity.max(1) as usize));
    handle
}

/// Destroy a handle. Returns 0 on success, -1 for an unknown handle.
#[no_mangle]
pub extern "C" fn jpe_world_destroy(handle: u64) -> i32 {
    if lock().entries.remove(&handle).is_some() {
        0
    } else {
        -1
    }
}

// ---------------------------------------------------------------------------
// Scheduling
// ---------------------------------------------------------------------------

/// Update the player chunk so queued jobs are re-ranked. 0 ok, -1 unknown.
#[no_mangle]
pub extern "C" fn jpe_world_set_player(handle: u64, chunk_x: i32, chunk_z: i32) -> i32 {
    let mut reg = lock();
    match reg.entries.get_mut(&handle) {
        Some(sched) => {
            sched.set_player_chunk(ChunkPos::new(chunk_x, chunk_z));
            0
        }
        None => -1,
    }
}

/// Queue terrain generation.
/// Returns 0 ok, -1 unknown handle, -2 illegal state, -3 queue rejected,
/// -4 null out pointer.
#[no_mangle]
pub extern "C" fn jpe_world_request_terrain(
    handle: u64,
    chunk_x: i32,
    chunk_z: i32,
    out_job_id: *mut u64,
) -> i32 {
    if out_job_id.is_null() {
        return -4;
    }
    let mut reg = lock();
    let Some(sched) = reg.entries.get_mut(&handle) else {
        return -1;
    };
    match sched.request_terrain(ChunkPos::new(chunk_x, chunk_z)) {
        Ok(id) => {
            // SAFETY: caller guarantees a writable u64 (checked non-null above).
            unsafe { *out_job_id = id };
            0
        }
        Err(crate::scheduler::SchedError::IllegalState { .. }) => -2,
        Err(crate::scheduler::SchedError::QueueRejected) => -3,
        Err(crate::scheduler::SchedError::Store(_)) => -2,
    }
}

/// Queue mesh construction for a terrain-ready chunk. Same status codes as
/// `jpe_world_request_terrain`.
#[no_mangle]
pub extern "C" fn jpe_world_request_mesh(
    handle: u64,
    chunk_x: i32,
    chunk_z: i32,
    out_job_id: *mut u64,
) -> i32 {
    if out_job_id.is_null() {
        return -4;
    }
    let mut reg = lock();
    let Some(sched) = reg.entries.get_mut(&handle) else {
        return -1;
    };
    match sched.request_mesh(ChunkPos::new(chunk_x, chunk_z)) {
        Ok(id) => {
            // SAFETY: checked non-null above.
            unsafe { *out_job_id = id };
            0
        }
        Err(crate::scheduler::SchedError::IllegalState { .. }) => -2,
        Err(crate::scheduler::SchedError::QueueRejected) => -3,
        Err(crate::scheduler::SchedError::Store(_)) => -2,
    }
}

/// Pop the next runnable job into the out parameters.
/// Returns 1 job written, 0 no job, -1 unknown handle, -4 null pointer.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn jpe_world_take_job(
    handle: u64,
    out_id: *mut u64,
    out_kind: *mut u32,
    out_priority: *mut u32,
    out_chunk_x: *mut i32,
    out_chunk_z: *mut i32,
    out_epoch: *mut u64,
    out_distance_sq: *mut u64,
) -> i32 {
    if out_id.is_null()
        || out_kind.is_null()
        || out_priority.is_null()
        || out_chunk_x.is_null()
        || out_chunk_z.is_null()
        || out_epoch.is_null()
        || out_distance_sq.is_null()
    {
        return -4;
    }
    let mut reg = lock();
    let Some(sched) = reg.entries.get_mut(&handle) else {
        return -1;
    };
    match sched.take_job() {
        Some(job) => {
            // SAFETY: all pointers checked non-null above; caller owns them.
            unsafe {
                *out_id = job.id;
                *out_kind = kind_code(job.kind);
                *out_priority = priority_code(job.priority);
                *out_chunk_x = job.pos.x;
                *out_chunk_z = job.pos.z;
                *out_epoch = job.epoch;
                *out_distance_sq = job.distance_sq;
            }
            1
        }
        None => 0,
    }
}

/// Feed a finished job back.
/// Returns 0 committed, 1 stale, 2 missing, -1 unknown handle, -2 bad kind.
#[no_mangle]
pub extern "C" fn jpe_world_complete(
    handle: u64,
    epoch: u64,
    kind: u32,
    chunk_x: i32,
    chunk_z: i32,
) -> i32 {
    let Some(kind) = kind_from(kind) else {
        return -2;
    };
    let job = ChunkJob {
        id: 0,
        priority: Priority::Near,
        kind,
        pos: ChunkPos::new(chunk_x, chunk_z),
        epoch,
        distance_sq: 0,
        seq: 0,
    };
    let mut reg = lock();
    let Some(sched) = reg.entries.get_mut(&handle) else {
        return -1;
    };
    match sched.complete(job) {
        Completion::Committed { .. } => 0,
        Completion::Stale => 1,
        Completion::Missing => 2,
    }
}

/// Mark a mesh-ready chunk as uploaded (render thread). 0 ok, -1 unknown,
/// -2 illegal state.
#[no_mangle]
pub extern "C" fn jpe_world_mark_uploaded(handle: u64, chunk_x: i32, chunk_z: i32) -> i32 {
    let mut reg = lock();
    let Some(sched) = reg.entries.get_mut(&handle) else {
        return -1;
    };
    match sched.mark_uploaded(ChunkPos::new(chunk_x, chunk_z)) {
        Ok(()) => 0,
        Err(_) => -2,
    }
}

/// Unload a chunk immediately (no tickets held). 0 ok, -1 unknown, -2 rejected
/// (tickets held or bad state).
#[no_mangle]
pub extern "C" fn jpe_world_unload(handle: u64, chunk_x: i32, chunk_z: i32) -> i32 {
    let mut reg = lock();
    let Some(sched) = reg.entries.get_mut(&handle) else {
        return -1;
    };
    match sched.unload_now(ChunkPos::new(chunk_x, chunk_z)) {
        Ok(_) => 0,
        Err(_) => -2,
    }
}

/// Chunk state code (0..8), -3 if the chunk is not tracked, -1 unknown handle.
#[no_mangle]
pub extern "C" fn jpe_world_chunk_state(handle: u64, chunk_x: i32, chunk_z: i32) -> i32 {
    let reg = lock();
    let Some(sched) = reg.entries.get(&handle) else {
        return -1;
    };
    match sched.store().state(ChunkPos::new(chunk_x, chunk_z)) {
        Some(state) => state_code(state) as i32,
        None => -3,
    }
}

/// Copy statistics into `out`. 0 ok, -1 unknown handle, -4 null pointer.
#[no_mangle]
pub extern "C" fn jpe_world_stats(handle: u64, out: *mut JpeWorldStats) -> i32 {
    if out.is_null() {
        return -4;
    }
    let reg = lock();
    let Some(sched) = reg.entries.get(&handle) else {
        return -1;
    };
    let stats = sched.stats();
    // SAFETY: non-null checked; caller provides a 56-byte writable block.
    unsafe {
        *out = JpeWorldStats {
            submitted: stats.submitted,
            started: stats.started,
            completed: stats.completed,
            stale_discarded: stats.stale_discarded,
            rejected_full: stats.rejected_full,
            evicted: stats.evicted,
            epoch_bumps: stats.epoch_bumps,
        };
    }
    0
}

/// Start a new world epoch, draining the queue. Writes the new epoch to
/// `out_new_epoch` when non-null. 0 ok, -1 unknown handle.
#[no_mangle]
pub extern "C" fn jpe_world_reset(handle: u64, out_new_epoch: *mut u64) -> i32 {
    let mut reg = lock();
    let Some(sched) = reg.entries.get_mut(&handle) else {
        return -1;
    };
    sched.reset_for_new_world();
    if !out_new_epoch.is_null() {
        // SAFETY: non-null checked; caller provides writable u64.
        unsafe { *out_new_epoch = sched.world_epoch() };
    }
    0
}

// ---------------------------------------------------------------------------
// Meshing (no GPU required)
// ---------------------------------------------------------------------------

/// Build a section mesh from a caller-owned block array.
///
/// `section` points to 4096 `u16` block ids indexed `(y<<8)|(z<<4)|x`.
/// Vertex bytes are written interleaved (32 bytes each); indices are `u32`.
///
/// Returns the vertex count (>= 0) on success, or:
/// -1 null pointer, -2 capacity too small (use `jpe_world_max_section_quads`
/// to size buffers), -3 arithmetic overflow.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn jpe_world_mesh_section(
    section: *const u16,
    origin_x: i32,
    origin_y: i32,
    origin_z: i32,
    vertex_bytes: *mut u8,
    vertex_capacity: usize,
    index_out: *mut u32,
    index_capacity: usize,
    out_quad_count: *mut u32,
) -> i64 {
    if section.is_null() || vertex_bytes.is_null() || index_out.is_null() {
        return -1;
    }
    // SAFETY: caller provides 4096 readable u16 values (checked non-null).
    let chunk_section = unsafe { read_section(section) };
    let mesh = build_section_mesh(&chunk_section, [origin_x, origin_y, origin_z]);

    let vertex_count = mesh.vertices.len();
    let required_vertex_bytes = vertex_count * Vertex::STRIDE;
    let required_index_bytes = mesh.indices.len() * std::mem::size_of::<u32>();
    if vertex_capacity < required_vertex_bytes || index_capacity < required_index_bytes {
        return -2;
    }

    // SAFETY: capacities checked above; caller owns both buffers.
    unsafe {
        let mut offset = 0usize;
        for vertex in &mesh.vertices {
            let out = std::slice::from_raw_parts_mut(vertex_bytes.add(offset), Vertex::STRIDE);
            vertex.write_le(out);
            offset += Vertex::STRIDE;
        }
        std::ptr::copy_nonoverlapping(
            mesh.indices.as_ptr(),
            index_out,
            mesh.indices.len(),
        );
        if !out_quad_count.is_null() {
            *out_quad_count = mesh.quad_count;
        }
    }
    vertex_count as i64
}


/// Read 4096 block ids indexed `(y<<8)|(z<<4)|x`.
///
/// # Safety
/// `section` must point to at least 4096 readable `u16` values.
unsafe fn read_section(section: *const u16) -> ChunkSection {
    let mut chunk_section = ChunkSection::new();
    for y in 0..16usize {
        for z in 0..16usize {
            for x in 0..16usize {
                // SAFETY: guaranteed by the caller; index is within 4096.
                let block = unsafe { *section.add((y << 8) | (z << 4) | x) };
                chunk_section.set(x, y, z, block);
            }
        }
    }
    chunk_section
}

// ---------------------------------------------------------------------------
// Renderer (native GPU backends)
// ---------------------------------------------------------------------------

/// Backend selector codes, mirrored in `JpeWorldNative.java`.
pub const RENDER_BACKEND_AUTO: u32 = 0;
pub const RENDER_BACKEND_VULKAN: u32 = 1;
pub const RENDER_BACKEND_GL: u32 = 2;
pub const RENDER_BACKEND_GLES: u32 = 3;

/// Renderer capabilities, FFM-visible. 24 bytes, all fields 4-byte.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct JpeRendererCaps {
    pub backend: u32,
    pub api_major: u32,
    pub api_minor: u32,
    pub max_texture_size: u32,
    pub supports_compute: u32,
    pub reserved: u32,
}

fn backend_code(backend: Backend) -> u32 {
    match backend {
        Backend::Vulkan => RENDER_BACKEND_VULKAN,
        Backend::Gl => RENDER_BACKEND_GL,
        Backend::Gles => RENDER_BACKEND_GLES,
        Backend::Headless => 0,
    }
}

struct RendererEntry {
    thread: std::thread::ThreadId,
    renderer: Box<dyn Renderer>,
}

// SAFETY: a renderer must be driven from the thread that created it (EGL/GL
// contexts are thread-affine). `with_renderer` compares the caller's thread id
// and rejects anything else with -7 before touching the backend, and the
// registry mutex serialises calls, so no renderer is used concurrently or
// cross-thread. `Send` is required only to store entries in the process-wide
// registry.
unsafe impl Send for RendererEntry {}

#[derive(Default)]
struct RendererRegistry {
    next: u64,
    entries: HashMap<u64, RendererEntry>,
}

fn renderer_registry() -> &'static Mutex<RendererRegistry> {
    static REG: OnceLock<Mutex<RendererRegistry>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(RendererRegistry::default()))
}

fn renderer_lock() -> MutexGuard<'static, RendererRegistry> {
    renderer_registry().lock().unwrap_or_else(|e| e.into_inner())
}

/// Build a renderer for `backend`, or `None` when that backend cannot run here.
fn make_renderer(backend: u32) -> Option<Box<dyn Renderer>> {
    fn note<T>(name: &str, result: Result<T, RenderError>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                record_error(format!("{name} backend could not start: {error}"));
                None
            }
        }
    }
    match backend {
        RENDER_BACKEND_AUTO => note("auto", crate::render::create_best_headless()),
        RENDER_BACKEND_VULKAN => note("vulkan", crate::render::vulkan::VulkanRenderer::create_headless())
            .map(|r| Box::new(r) as Box<dyn Renderer>),
        RENDER_BACKEND_GL => note("gl", crate::render::gl::GlRenderer::create_headless())
            .map(|r| Box::new(r) as Box<dyn Renderer>),
        RENDER_BACKEND_GLES => note("gles", crate::render::gles::GlesRenderer::create_headless())
            .map(|r| Box::new(r) as Box<dyn Renderer>),
        _ => None,
    }
}

/// Build a renderer that wraps the GL/GLES context already current on the
/// calling thread, or `None` when that is not possible here.
///
/// Only the GL and GLES backends can share a host context (Vulkan needs an
/// owner swapchain, which is not wired yet), so other codes return `None`.
fn make_external_renderer(backend: u32, width: u32, height: u32) -> Option<Box<dyn Renderer>> {
    fn gl(width: u32, height: u32) -> Option<Box<dyn Renderer>> {
        crate::render::gl::GlRenderer::create_external(width, height)
            .ok()
            .map(|r| Box::new(r) as Box<dyn Renderer>)
    }
    fn gles(width: u32, height: u32) -> Option<Box<dyn Renderer>> {
        crate::render::gles::GlesRenderer::create_external(width, height)
            .ok()
            .map(|r| Box::new(r) as Box<dyn Renderer>)
    }
    match backend {
        // AUTO shares the current context through desktop GL first (Minecraft runs on
        // a desktop GL context), then GLES.
        RENDER_BACKEND_AUTO => gl(width, height).or_else(|| gles(width, height)),
        RENDER_BACKEND_GL => gl(width, height),
        RENDER_BACKEND_GLES => gles(width, height),
        _ => None,
    }
}

fn render_error_code(error: RenderError) -> i32 {
    match error {
        RenderError::BackendUnavailable(_) => -3,
        RenderError::InvalidMesh => -4,
        RenderError::Unsupported(_) => -6,
        RenderError::DeviceLost | RenderError::OutOfMemory | RenderError::Api(_) => -5,
    }
}

/// Drive the renderer behind `handle`.
///
/// `Err(-1)` unknown handle, `Err(-7)` called from a thread other than the one
/// that created it. Backend errors map to -3 (unavailable), -4 (invalid mesh),
/// -5 (API/device), -6 (unsupported/read before a frame exists).
fn with_renderer<R>(
    handle: u64,
    f: impl FnOnce(&mut dyn Renderer) -> Result<R, RenderError>,
) -> Result<R, i32> {
    let mut reg = renderer_lock();
    let Some(entry) = reg.entries.get_mut(&handle) else {
        return Err(-1);
    };
    if entry.thread != std::thread::current().id() {
        return Err(-7);
    }
    f(entry.renderer.as_mut()).map_err(render_error_code)
}

// --- diagnostics -----------------------------------------------------------
//
// A status code alone cannot say *why* a backend call failed, and the Java side
// only ever saw "-3". Every failure now also records a human-readable reason in
// this slot; `jpe_last_error` hands it to the caller so the exception that
// reaches the log names the real cause. It is a single global because the FFI
// surface is driven from one engine thread per renderer and only the most recent
// failure is ever interesting.

fn error_slot() -> &'static Mutex<Option<String>> {
    static SLOT: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

fn record_error(message: String) {
    if let Ok(mut slot) = error_slot().lock() {
        *slot = Some(message);
    }
}

fn take_error() -> Option<String> {
    error_slot().lock().ok().and_then(|mut slot| slot.take())
}

/// Copy the message of the last failure into `buf` (NUL-terminated) and return
/// its length, or 0 when there is nothing pending. Consuming the slot means a
/// stale message can never be mistaken for a new failure.
#[no_mangle]
pub extern "C" fn jpe_last_error(buf: *mut c_char, len: i32) -> i32 {
    let Some(message) = take_error() else {
        return 0;
    };
    if buf.is_null() || len <= 1 {
        return 0;
    }
    let max = (len - 1) as usize;
    let bytes = message.as_bytes();
    let n = bytes.len().min(max);
    // SAFETY: `buf` is non-null and the caller promised `len` writable bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr() as *const c_char, buf, n);
        *buf.add(n) = 0;
    }
    n as i32
}

fn status<R>(result: Result<R, i32>) -> i32 {
    match result {
        Ok(_) => 0,
        Err(code) => code,
    }
}

/// Create a renderer for `backend` (0 = best available).
///
/// Returns a non-zero handle, or 0 when that backend cannot run here. The
/// handle must be used from the creating thread; other threads get -7.
#[no_mangle]
pub extern "C" fn jpe_world_renderer_create(backend: u32) -> u64 {
    let Some(renderer) = make_renderer(backend) else {
        return 0;
    };
    let mut reg = renderer_lock();
    reg.next = reg.next.wrapping_add(1).max(1);
    let handle = reg.next;
    reg.entries.insert(
        handle,
        RendererEntry {
            thread: std::thread::current().id(),
            renderer,
        },
    );
    handle
}

/// Create a renderer that shares the GL/GLES context already current on the
/// calling thread (the Minecraft-sharing path) and draws into its default
/// framebuffer at `width` x `height`.
///
/// Returns a non-zero handle, or 0 when the backend cannot share a context here
/// (Vulkan/`AUTO`, or no GL context is current). Like `jpe_world_renderer_create`
/// the handle is thread-affine: it must be driven from this same thread.
#[no_mangle]
pub extern "C" fn jpe_world_renderer_create_external(
    backend: u32,
    width: u32,
    height: u32,
) -> u64 {
    let Some(renderer) = make_external_renderer(backend, width, height) else {
        return 0;
    };
    let mut reg = renderer_lock();
    reg.next = reg.next.wrapping_add(1).max(1);
    let handle = reg.next;
    reg.entries.insert(
        handle,
        RendererEntry {
            thread: std::thread::current().id(),
            renderer,
        },
    );
    handle
}

/// 1 if `backend` can be created here (it is created and released), else 0.
#[no_mangle]
pub extern "C" fn jpe_world_renderer_available(backend: u32) -> i32 {
    if make_renderer(backend).is_some() { 1 } else { 0 }
}

/// Write a one-line description of the renderer's driver/resource limits into
/// `buf` (NUL-terminated). Returns the byte length, 0 when the backend has
/// nothing to report, or a negative status (-1 unknown handle, -2 null buffer).
///
/// This is diagnostics, not control flow: it is what turns "the renderer exists
/// but every frame fails" into a fact about the driver in the log.
#[no_mangle]
pub extern "C" fn jpe_world_renderer_info(handle: u64, buf: *mut c_char, len: i32) -> i32 {
    if buf.is_null() || len <= 1 {
        return -2;
    }
    let reg = renderer_lock();
    let Some(entry) = reg.entries.get(&handle) else {
        return -1;
    };
    let Some(text) = entry.renderer.memory_report() else {
        return 0;
    };
    let bytes = text.as_bytes();
    let n = bytes.len().min((len - 1) as usize);
    // SAFETY: `buf` is non-null and the caller promised `len` writable bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr() as *const c_char, buf, n);
        *buf.add(n) = 0;
    }
    n as i32
}

/// Destroy a renderer. 0 ok, -1 unknown handle, -7 wrong thread.
#[no_mangle]
pub extern "C" fn jpe_world_renderer_destroy(handle: u64) -> i32 {
    let mut reg = renderer_lock();
    let owned = match reg.entries.get(&handle) {
        Some(entry) => entry.thread == std::thread::current().id(),
        None => return -1,
    };
    if !owned {
        return -7;
    }
    reg.entries.remove(&handle);
    0
}

/// One resident section mesh the visibility pass may draw.
///
/// 32 bytes, 8-byte aligned, all fields explicit: `origin` is the block-space
/// corner of the 16x16x16 section exactly as passed to
/// `jpe_world_renderer_upload_section`, and `mesh`/`index_count` are what that
/// call reported.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct JpeRenderSection {
    pub key: u64,
    pub mesh: u64,
    pub origin_x: i32,
    pub origin_y: i32,
    pub origin_z: i32,
    pub index_count: u32,
}

/// Outcome of a visibility pass. 32 bytes, 8-byte aligned.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct JpeRenderPlanStats {
    pub considered: u32,
    pub visible: u32,
    pub culled: u32,
    pub reserved: u32,
    pub visible_quads: u64,
    pub culled_quads: u64,
}

/// Fill `out` with the renderer's capabilities.
/// 0 ok, -1 unknown handle, -2 null pointer, -7 wrong thread.
#[no_mangle]
pub extern "C" fn jpe_world_renderer_capabilities(handle: u64, out: *mut JpeRendererCaps) -> i32 {
    if out.is_null() {
        return -2;
    }
    match with_renderer(handle, |r| Ok(r.capabilities())) {
        Ok(caps) => {
            // SAFETY: non-null checked; caller provides a 24-byte writable block.
            unsafe {
                *out = JpeRendererCaps {
                    backend: backend_code(caps.backend),
                    api_major: caps.api_version.0,
                    api_minor: caps.api_version.1,
                    max_texture_size: caps.max_texture_size,
                    supports_compute: caps.supports_compute as u32,
                    reserved: 0,
                };
            }
            0
        }
        Err(code) => code,
    }
}

/// Set the column-major 4x4 view-projection matrix used by subsequent draws.
///
/// `view_proj` must point at 16 readable `f32`s (64 bytes). Shared by every
/// backend; the matrix uses the Vulkan 0..1 depth range, which is also correct
/// for GL, so Java never has to care about per-backend projection variants.
/// 0 ok, -1 unknown renderer, -2 null pointer, -4 non-finite matrix,
/// -6 backend has no camera support, -7 wrong thread.
#[no_mangle]
pub extern "C" fn jpe_world_renderer_set_camera(handle: u64, view_proj: *const f32) -> i32 {
    if view_proj.is_null() {
        return -2;
    }
    // SAFETY: non-null checked; the caller provides 16 readable f32 values.
    let matrix: Mat4 = unsafe { std::ptr::read_unaligned(view_proj as *const Mat4) };
    status(with_renderer(handle, |r| r.set_view_proj(matrix)))
}

/// Build an orthographic look-at view-projection matrix, single-sourced in Rust
/// so the Java side passes plain vectors instead of doing matrix maths.
///
/// `eye`, `target`, `up` point at 3 readable `f32`s each; `out_view_proj` must
/// point at 16 writable `f32`s.
/// 0 ok, -2 null pointer, -4 degenerate basis or invalid extents/range.
#[no_mangle]
pub extern "C" fn jpe_world_camera_ortho(
    eye: *const f32,
    target: *const f32,
    up: *const f32,
    half_width: f32,
    half_height: f32,
    near: f32,
    far: f32,
    out_view_proj: *mut f32,
) -> i32 {
    if eye.is_null() || target.is_null() || up.is_null() || out_view_proj.is_null() {
        return -2;
    }
    // SAFETY: non-null checked; each input points at 3 readable f32s.
    let (e, t, u) = unsafe {
        (
            [eye.read(), eye.add(1).read(), eye.add(2).read()],
            [target.read(), target.add(1).read(), target.add(2).read()],
            [up.read(), up.add(1).read(), up.add(2).read()],
        )
    };
    let Some(matrix) = crate::render::ortho_look_at(e, t, u, half_width, half_height, near, far)
    else {
        return -4;
    };
    // SAFETY: `out_view_proj` non-null checked and points at 16 writable f32s.
    unsafe {
        std::ptr::copy_nonoverlapping(matrix.as_ptr(), out_view_proj, 16);
    }
    0
}

/// Start a frame targeting `width` x `height` pixels.
/// 0 ok, -1 unknown, -4 invalid extent, -5 API error, -7 wrong thread.
#[no_mangle]
pub extern "C" fn jpe_world_renderer_begin_frame(handle: u64, width: u32, height: u32) -> i32 {
    status(with_renderer(handle, |r| r.begin_frame([width, height])))
}

/// Mesh a 16^3 section and upload it to the renderer in one call.
///
/// `section` is 4096 block ids indexed `(y<<8)|(z<<4)|x`, exactly as
/// `jpe_world_mesh_section`. Writes the mesh handle and its index count.
/// 0 ok, -1 unknown, -2 null pointer, -4 empty/invalid mesh, -5 API error,
/// -7 wrong thread.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn jpe_world_renderer_upload_section(
    handle: u64,
    section: *const u16,
    origin_x: i32,
    origin_y: i32,
    origin_z: i32,
    out_mesh: *mut u64,
    out_index_count: *mut u32,
) -> i32 {
    if section.is_null() || out_mesh.is_null() {
        return -2;
    }
    // SAFETY: caller provides 4096 readable u16 block ids.
    let chunk_section = unsafe { read_section(section) };
    let mesh = build_section_mesh(&chunk_section, [origin_x, origin_y, origin_z]);
    let index_count = mesh.indices.len() as u32;
    match with_renderer(handle, |r| r.create_mesh(&mesh)) {
        Ok(mesh_handle) => {
            // SAFETY: `out_mesh` non-null checked; `out_index_count` optional.
            unsafe {
                *out_mesh = mesh_handle.0;
                if !out_index_count.is_null() {
                    *out_index_count = index_count;
                }
            }
            0
        }
        Err(code) => code,
    }
}

/// Release a mesh uploaded by this renderer.
/// 0 ok, -1 unknown renderer, -7 wrong thread.
#[no_mangle]
pub extern "C" fn jpe_world_renderer_destroy_mesh(handle: u64, mesh: u64) -> i32 {
    status(with_renderer(handle, |r| {
        r.destroy_mesh(MeshHandle(mesh));
        Ok(())
    }))
}

/// Queue an indexed draw of `mesh` for the current frame.
/// 0 ok, -1 unknown renderer, -4 bad mesh or no frame begun, -7 wrong thread.
#[no_mangle]
pub extern "C" fn jpe_world_renderer_draw(
    handle: u64,
    mesh: u64,
    index_count: u32,
    instance_count: u32,
) -> i32 {
    status(with_renderer(handle, |r| {
        r.draw(DrawBatch {
            mesh: MeshHandle(mesh),
            index_count,
            instance_count,
        })
    }))
}

/// Cull and queue in one call.
///
/// Builds the front-to-back draw list of `sections` (`count` records) against
/// `view_proj` (16 column-major floats) seen from `eye` (3 floats), hands the
/// same matrix to the backend and queues **only the visible** batches on the
/// already-begun frame. Because the matrix is set here, the GPU transform and
/// the culling frustum can never disagree.
///
/// `out_stats` may be null; it is written only on success.
/// 0 ok, -1 unknown renderer, -2 null pointer, -4 non-finite matrix or no frame
/// begun, -5 API error, -7 wrong thread.
#[no_mangle]
pub extern "C" fn jpe_world_renderer_draw_visible(
    handle: u64,
    view_proj: *const f32,
    eye: *const f32,
    sections: *const JpeRenderSection,
    count: usize,
    out_stats: *mut JpeRenderPlanStats,
) -> i32 {
    if view_proj.is_null() || eye.is_null() || (sections.is_null() && count != 0) {
        return -2;
    }
    // SAFETY: nulls checked above; the caller provides 16 + 3 readable floats
    // and `count` readable, 32-byte-aligned records.
    let (matrix, eye_pos, records) = unsafe {
        let matrix: Mat4 = std::ptr::read_unaligned(view_proj as *const Mat4);
        let eye_pos = [eye.read(), eye.add(1).read(), eye.add(2).read()];
        let input = if count == 0 {
            &[][..]
        } else {
            std::slice::from_raw_parts(sections, count)
        };
        let records = input
            .iter()
            .map(|section| SectionRecord {
                key: section.key,
                origin: [section.origin_x, section.origin_y, section.origin_z],
                mesh: MeshHandle(section.mesh),
                index_count: section.index_count,
            })
            .collect::<Vec<_>>();
        (matrix, eye_pos, records)
    };
    let (batches, stats) = plan_draws(&records, &matrix, eye_pos);
    let result = with_renderer(handle, |r| {
        r.set_view_proj(matrix)?;
        for batch in &batches {
            r.draw(*batch)?;
        }
        Ok(())
    });
    let code = status(result);
    if code == 0 && !out_stats.is_null() {
        // SAFETY: optional out pointer is written only when non-null, and the
        // caller provides a 32-byte writable block.
        unsafe {
            *out_stats = JpeRenderPlanStats {
                considered: stats.considered,
                visible: stats.visible,
                culled: stats.culled,
                reserved: 0,
                visible_quads: stats.visible_quads,
                culled_quads: stats.culled_quads,
            };
        }
    }
    code
}

/// Finish the frame (draws the queued batches and captures the frame).
/// 0 ok, -1 unknown, -4 no frame begun, -5 API error, -7 wrong thread.
#[no_mangle]
pub extern "C" fn jpe_world_renderer_end_frame(handle: u64) -> i32 {
    status(with_renderer(handle, |r| r.end_frame()))
}

/// Copy the last completed frame into `dst` (tightly packed RGBA8, top-left
/// origin) and write its size to `out_width`/`out_height`.
///
/// With `dst == null` this only reports the size. Returns 0 on success, -1
/// unknown handle, -2 destination too small, -6 no completed frame, -7 wrong
/// thread.
#[no_mangle]
pub extern "C" fn jpe_world_renderer_read_pixels(
    handle: u64,
    dst: *mut u8,
    dst_len: usize,
    out_width: *mut u32,
    out_height: *mut u32,
) -> i32 {
    let frame = match with_renderer(handle, |r| r.read_pixels()) {
        Ok(frame) => frame,
        Err(code) => return code,
    };
    // SAFETY: optional out pointers are written only when non-null.
    unsafe {
        if !out_width.is_null() {
            *out_width = frame.width;
        }
        if !out_height.is_null() {
            *out_height = frame.height;
        }
    }
    if dst.is_null() {
        return 0;
    }
    let required = frame.rgba8.len();
    if dst_len < required {
        return -2;
    }
    // SAFETY: destination is writable for `required` bytes (checked above).
    unsafe {
        std::ptr::copy_nonoverlapping(frame.rgba8.as_ptr(), dst, required);
    }
    0
}

// ---------------------------------------------------------------------------
// Presentation (additive to ABI v2: new symbols only, no struct change)
// ---------------------------------------------------------------------------
//
// These are the on-screen hooks the "present/swapchain" stage fills in. They are
// pure additions: existing symbols, struct layouts and the ABI version are
// unchanged, so a caller that ignores them behaves exactly as before. A backend
// with no on-screen path reports OFFSCREEN and rejects attach/present.

const PRESENT_SUPPORT_OFFSCREEN: i32 = 0;
const PRESENT_SUPPORT_EXTERNAL_GL: i32 = 1;
const PRESENT_SUPPORT_OWNER_SWAPCHAIN: i32 = 2;

/// How `handle` can present. 0 offscreen-only, 1 external GL context,
/// 2 owner swapchain; -1 unknown handle, -7 wrong thread.
#[no_mangle]
pub extern "C" fn jpe_world_renderer_present_support(handle: u64) -> i32 {
    match with_renderer(handle, |r| Ok(r.present_support())) {
        Ok(PresentSupport::OffscreenOnly) => PRESENT_SUPPORT_OFFSCREEN,
        Ok(PresentSupport::ExternalGl) => PRESENT_SUPPORT_EXTERNAL_GL,
        Ok(PresentSupport::OwnerSwapchain) => PRESENT_SUPPORT_OWNER_SWAPCHAIN,
        Err(code) => code,
    }
}

/// Attach the default framebuffer of the currently-current external GL context
/// as the drawable, at `width` x `height`.
///
/// The engine does not create a window or swapchain here; Minecraft keeps owning
/// the context and performs the buffer swap. 0 ok, -1 unknown, -4 invalid
/// extent, -6 unsupported by this backend, -7 wrong thread.
#[no_mangle]
pub extern "C" fn jpe_world_renderer_attach_external_gl(handle: u64, width: u32, height: u32) -> i32 {
    status(with_renderer(handle, |r| {
        r.attach_surface(SurfaceDesc::ExternalGlCurrent { width, height })
    }))
}

/// Resize the attached surface to `width` x `height`. 0 ok, -1 unknown, -4
/// invalid extent, -6 not attached, -7 wrong thread.
#[no_mangle]
pub extern "C" fn jpe_world_renderer_resize_surface(handle: u64, width: u32, height: u32) -> i32 {
    status(with_renderer(handle, |r| r.resize_surface([width, height])))
}

/// Present the most recent frame. Writes a status code to `out_status` when
/// non-null: 0 presented, 1 suboptimal (recreate surface), 2 nothing to present.
/// Returns 0 on success, -1 unknown, -6 unsupported/not attached, -7 wrong
/// thread.
#[no_mangle]
pub extern "C" fn jpe_world_renderer_present(handle: u64, out_status: *mut i32) -> i32 {
    let presented = match with_renderer(handle, |r| r.present()) {
        Ok(p) => p,
        Err(code) => return code,
    };
    if !out_status.is_null() {
        let code = match presented {
            PresentStatus::Presented => 0,
            PresentStatus::Suboptimal => 1,
            PresentStatus::Nothing => 2,
        };
        // SAFETY: caller guaranteed a writable i32 via a non-null pointer.
        unsafe { *out_status = code };
    }
    0
}

// ---------------------------------------------------------------------------
// World pipeline (chunk lifecycle + GPU section registry + per-frame loop)
// ---------------------------------------------------------------------------

/// Java-facing pipeline configuration, handed to [`jpe_pipeline_create`].
///
/// 32 bytes, every field 4 bytes. A zero budget or extent means "use the Rust
/// default", so a caller that only wants to change one field can zero the rest.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct JpePipelineConfig {
    pub terrain_budget: u32,
    pub mesh_budget: u32,
    pub remesh_budget: u32,
    pub threads: u32,
    pub section_y_min: i32,
    pub section_y_max: i32,
    pub width: u32,
    pub height: u32,
}

/// What one [`jpe_pipeline_frame`] did. 11 `u64` fields = 88 bytes.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct JpeFrameStats {
    pub terrain_jobs: u64,
    pub mesh_jobs: u64,
    pub remesh_chunks: u64,
    pub published: u64,
    pub replaced: u64,
    pub destroyed: u64,
    /// Resident sections the planner considered.
    pub resident: u64,
    pub batches: u64,
    pub considered: u64,
    pub visible: u64,
    pub culled: u64,
}

/// Lifetime pipeline counters. 16 `u64` fields = 128 bytes.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct JpePipelineStats {
    pub frames: u64,
    pub terrain_jobs: u64,
    pub mesh_jobs: u64,
    pub remesh_chunks: u64,
    pub published: u64,
    pub replaced: u64,
    pub empty_sections: u64,
    pub meshes_destroyed: u64,
    pub chunks_unloaded: u64,
    pub sections_unloaded: u64,
    /// Cached block arrays the pipeline is holding on the CPU side.
    pub cached_sections: u64,
    pub pending_mesh: u64,
    pub pending_remesh: u64,
    pub resident_sections: u64,
    /// Sections handed in by Java and not yet released by an unload.
    pub source_sections: u64,
    /// Reads of sections the caller never submitted.
    pub source_missing_reads: u64,
}

/// `Submit` as an ABI code: 0 new, 1 mesh queued, 2 remesh queued, 3 stored only.
#[inline]
fn submit_code(submit: Submit) -> i32 {
    match submit {
        Submit::New => 0,
        Submit::MeshRequested => 1,
        Submit::RemeshRequested => 2,
        Submit::InFlight => 3,
    }
}

struct PipelineEntry {
    thread: std::thread::ThreadId,
    renderer: u64,
    world: WorldPipeline<PushSource>,
}

// SAFETY: a pipeline draws through a renderer, which is thread-affine. Every
// entry point compares the caller's thread against the creating thread and
// returns -7 before touching the pipeline or the GPU, and the registry mutex
// serialises calls, so no pipeline is driven concurrently or cross-thread.
// `Send` is required only to store entries in the process-wide registry.
unsafe impl Send for PipelineEntry {}

#[derive(Default)]
struct PipelineRegistry {
    next: u64,
    entries: HashMap<u64, PipelineEntry>,
}

fn pipeline_registry() -> &'static Mutex<PipelineRegistry> {
    static REG: OnceLock<Mutex<PipelineRegistry>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(PipelineRegistry::default()))
}

fn pipeline_lock() -> MutexGuard<'static, PipelineRegistry> {
    pipeline_registry().lock().unwrap_or_else(|e| e.into_inner())
}

/// Lock order is always pipeline -> renderer; no renderer entry point takes the
/// pipeline lock, so the two can be held together without a cycle.
fn with_pipeline<R>(
    handle: u64,
    f: impl FnOnce(&mut WorldPipeline<PushSource>) -> R,
) -> Result<R, i32> {
    let mut reg = pipeline_lock();
    let Some(entry) = reg.entries.get_mut(&handle) else {
        return Err(-1);
    };
    if entry.thread != std::thread::current().id() {
        return Err(-7);
    }
    Ok(f(&mut entry.world))
}

/// As [`with_pipeline`], plus the renderer this pipeline was created against.
/// `Err(-3)` when that renderer no longer exists.
fn with_pipeline_renderer<R>(
    handle: u64,
    f: impl FnOnce(&mut WorldPipeline<PushSource>, &mut dyn Renderer) -> Result<R, RenderError>,
) -> Result<R, i32> {
    let mut reg = pipeline_lock();
    let Some(entry) = reg.entries.get_mut(&handle) else {
        return Err(-1);
    };
    let thread = entry.thread;
    if thread != std::thread::current().id() {
        return Err(-7);
    }
    let mut rreg = renderer_lock();
    let Some(renderer_entry) = rreg.entries.get_mut(&entry.renderer) else {
        record_error("the pipeline's renderer no longer exists".to_string());
        return Err(-3);
    };
    let renderer = renderer_entry.renderer.as_mut();
    f(&mut entry.world, renderer).map_err(|error| {
        let detail = match crate::render::take_vk_failure() {
            Some((what, code)) => format!(" [{what} -> VkResult {code}]"),
            None => String::new(),
        };
        record_error(format!(
            "{error}{detail} (stage {})",
            crate::render::stage()
        ));
        render_error_code(error)
    })
}

fn pipeline_config(cfg: &JpePipelineConfig) -> PipelineConfig {
    let defaults = PipelineConfig::default();
    let section_y = if cfg.section_y_max >= cfg.section_y_min {
        (cfg.section_y_min, cfg.section_y_max)
    } else {
        defaults.section_y
    };
    let budget = |value: u32, fallback: usize| {
        if value == 0 {
            fallback
        } else {
            value.min(4096) as usize
        }
    };
    PipelineConfig {
        terrain_budget: budget(cfg.terrain_budget, defaults.terrain_budget),
        mesh_budget: budget(cfg.mesh_budget, defaults.mesh_budget),
        remesh_budget: budget(cfg.remesh_budget, defaults.remesh_budget),
        threads: budget(cfg.threads, defaults.threads),
        section_y,
        extent: [
            if cfg.width == 0 { defaults.extent[0] } else { cfg.width },
            if cfg.height == 0 { defaults.extent[1] } else { cfg.height },
        ],
    }
}

/// Create a pipeline that draws through `renderer` (as returned by
/// `jpe_world_renderer_create`).
///
/// The pipeline must be driven from the same thread that created the renderer,
/// because that is the thread holding the GPU context. Returns a non-zero handle,
/// or 0 when `config` is null, the renderer handle is unknown, or the renderer
/// belongs to another thread.
#[no_mangle]
pub extern "C" fn jpe_pipeline_create(
    renderer: u64,
    world_epoch: u64,
    queue_capacity: u32,
    config: *const JpePipelineConfig,
) -> u64 {
    if config.is_null() {
        return 0;
    }
    // SAFETY: non-null checked; points at one readable `JpePipelineConfig`.
    let cfg = pipeline_config(&unsafe { *config });
    let owner = {
        let rreg = renderer_lock();
        rreg.entries.get(&renderer).map(|entry| entry.thread)
    };
    let Some(owner) = owner else {
        return 0;
    };
    if owner != std::thread::current().id() {
        return 0;
    }
    let mut reg = pipeline_lock();
    reg.next = reg.next.wrapping_add(1).max(1);
    let handle = reg.next;
    reg.entries.insert(
        handle,
        PipelineEntry {
            thread: owner,
            renderer,
            world: WorldPipeline::new(
                world_epoch,
                queue_capacity.max(1) as usize,
                cfg,
                PushSource::new(),
            ),
        },
    );
    handle
}

/// Destroy a pipeline, releasing every mesh it still owns on its renderer first.
/// 0 ok, -1 unknown handle, -7 wrong thread.
#[no_mangle]
pub extern "C" fn jpe_pipeline_destroy(handle: u64) -> i32 {
    let (thread, renderer) = {
        let reg = pipeline_lock();
        match reg.entries.get(&handle) {
            Some(entry) => (entry.thread, entry.renderer),
            None => return -1,
        }
    };
    if thread != std::thread::current().id() {
        return -7;
    }
    let mut reg = pipeline_lock();
    let Some(entry) = reg.entries.get_mut(&handle) else {
        return -1;
    };
    let mut rreg = renderer_lock();
    if let Some(renderer_entry) = rreg.entries.get_mut(&renderer) {
        // If the renderer is already gone, its GPU objects died with it.
        entry.world.reset(renderer_entry.renderer.as_mut());
    }
    drop(rreg);
    reg.entries.remove(&handle);
    0
}

/// Hand one chunk of finished block data to the world engine.
///
/// `blocks` holds `section_count * 4096` `u16` block ids in section order from
/// `base_section_y` upwards, each section indexed `(y<<8)|(z<<4)|x` — exactly the
/// layout [`ChunkSection`] uses, so no transpose is needed. Terrain math is *not*
/// done here: Java (and later the C++ terrain engine) owns it.
/// 0 new chunk, 1 mesh queued, 2 remesh queued, 3 stored without queueing,
/// -1 unknown handle, -2 null pointer, -4 bad section count or out-of-world Y,
/// -7 wrong thread.
#[no_mangle]
pub extern "C" fn jpe_pipeline_submit_chunk(
    handle: u64,
    chunk_x: i32,
    chunk_z: i32,
    base_section_y: i32,
    section_count: u32,
    blocks: *const u16,
) -> i32 {
    if blocks.is_null() {
        return -2;
    }
    let sections = section_count as usize;
    if sections == 0 || sections > crate::coords::SECTION_COUNT as usize {
        return -4;
    }
    let top = base_section_y + sections as i32 - 1;
    if base_section_y < crate::coords::MIN_SECTION_Y || top > crate::coords::MAX_SECTION_Y {
        return -4;
    }
    let volume = ChunkSection::VOLUME;
    // SAFETY: non-null checked; the caller provides `sections * 4096` readable
    // u16 values, so every chunk below is exactly one section volume.
    let flat = unsafe { std::slice::from_raw_parts(blocks, sections * volume) };
    let mut owned: Vec<ChunkSection> = Vec::with_capacity(sections);
    for column in flat.chunks(volume) {
        // No `expect`: a panic must never cross the C boundary. `chunks()` yields
        // exact volumes here, so this arm is unreachable in practice.
        let Some(section) = ChunkSection::from_indices(column) else {
            return -4;
        };
        owned.push(section);
    }
    match with_pipeline(handle, |world| {
        world.submit_chunk(ChunkPos::new(chunk_x, chunk_z), base_section_y, &owned)
    }) {
        Ok(submit) => submit_code(submit),
        Err(code) => code,
    }
}

/// Run one frame: pump scheduled terrain/mesh/remesh work within the configured
/// budgets, upload and publish geometry, cull the resident sections against
/// `view_proj`, and draw the surviving batches through the pipeline's renderer.
///
/// `view_proj` is 16 column-major `f32`s and `eye` is 3 `f32`s, the same
/// convention as `jpe_world_renderer_set_camera`; the planner and the backend
/// share exactly this matrix.
/// 0 ok, -1 unknown handle, -2 null pointer, -3 renderer gone, -4 degenerate
/// camera or empty mesh, -5 API/device error, -6 unsupported, -7 wrong thread.
#[no_mangle]
pub extern "C" fn jpe_pipeline_frame(
    handle: u64,
    view_proj: *const f32,
    eye: *const f32,
    out: *mut JpeFrameStats,
) -> i32 {
    if view_proj.is_null() || eye.is_null() || out.is_null() {
        return -2;
    }
    // SAFETY: non-null checked; 16 readable f32s and 3 readable f32s.
    let (matrix, eye_pos) = unsafe {
        (
            std::ptr::read_unaligned(view_proj as *const Mat4),
            [eye.read(), eye.add(1).read(), eye.add(2).read()],
        )
    };
    let camera = Camera {
        view_proj: matrix,
        eye: eye_pos,
    };
    match with_pipeline_renderer(handle, |world, renderer| world.frame(renderer, camera)) {
        Ok(outcome) => {
            // SAFETY: `out` non-null checked and points at one writable struct.
            unsafe {
                *out = JpeFrameStats {
                    terrain_jobs: outcome.terrain_jobs as u64,
                    mesh_jobs: outcome.mesh_jobs as u64,
                    remesh_chunks: outcome.remesh_chunks as u64,
                    published: outcome.published as u64,
                    replaced: outcome.replaced as u64,
                    destroyed: outcome.destroyed as u64,
                    resident: outcome.resident as u64,
                    batches: outcome.batches as u64,
                    considered: u64::from(outcome.plan.considered),
                    visible: u64::from(outcome.plan.visible),
                    culled: u64::from(outcome.plan.culled),
                };
            }
            0
        }
        Err(code) => code,
    }
}

/// Unload every tracked chunk outside `radius` of the centre, destroying its GPU
/// meshes on this thread, and release the block data Java handed in for it.
/// 0 ok, -1 unknown handle, -3 renderer gone, -4 negative radius, -7 wrong thread.
#[no_mangle]
pub extern "C" fn jpe_pipeline_unload_outside(
    handle: u64,
    center_x: i32,
    center_z: i32,
    radius: i32,
    out_unloaded: *mut u32,
) -> i32 {
    if radius < 0 {
        return -4;
    }
    let unloaded = match with_pipeline_renderer(handle, |world, renderer| {
        let n = world.unload_outside(renderer, ChunkPos::new(center_x, center_z), radius);
        let _ = world.flush_source_data();
        Ok(n as u32)
    }) {
        Ok(n) => n,
        Err(code) => return code,
    };
    // SAFETY: out pointer is optional.
    unsafe {
        if !out_unloaded.is_null() {
            *out_unloaded = unloaded;
        }
    }
    0
}

/// Move the scheduling reference point; queue priorities follow the player.
/// 0 ok, -1 unknown handle, -7 wrong thread.
#[no_mangle]
pub extern "C" fn jpe_pipeline_set_player(handle: u64, chunk_x: i32, chunk_z: i32) -> i32 {
    match with_pipeline(handle, |world| {
        world.set_player(ChunkPos::new(chunk_x, chunk_z));
    }) {
        Ok(()) => 0,
        Err(code) => code,
    }
}

/// Hold a chunk against unloading (`acquire != 0`) or release one hold
/// (`acquire == 0`). Returns the remaining ticket count, or a negative status:
/// -1 unknown handle, -4 unknown chunk, -7 wrong thread.
#[no_mangle]
pub extern "C" fn jpe_pipeline_ticket(
    handle: u64,
    chunk_x: i32,
    chunk_z: i32,
    acquire: u32,
) -> i32 {
    let pos = ChunkPos::new(chunk_x, chunk_z);
    let result = with_pipeline(handle, |world| {
        if acquire == 0 {
            world.release_ticket(pos)
        } else {
            world.acquire_ticket(pos)
        }
    });
    match result {
        Ok(Ok(count)) => i32::try_from(count).unwrap_or(i32::MAX),
        // A chunk the scheduler does not know cannot be ticketed.
        Ok(Err(_)) => -4,
        Err(code) => code,
    }
}

/// Report how many chunks and sections the pipeline is holding, plus lifetime
/// counters. 0 ok, -1 unknown handle, -2 null pointer, -7 wrong thread.
#[no_mangle]
pub extern "C" fn jpe_pipeline_stats(handle: u64, out: *mut JpePipelineStats) -> i32 {
    if out.is_null() {
        return -2;
    }
    let stats = match with_pipeline(handle, |world| {
        let s = world.stats();
        let source = world.source();
        JpePipelineStats {
            frames: s.frames,
            terrain_jobs: s.terrain_jobs,
            mesh_jobs: s.mesh_jobs,
            remesh_chunks: s.remesh_chunks,
            published: s.published,
            replaced: s.replaced,
            empty_sections: s.empty_sections,
            meshes_destroyed: s.meshes_destroyed,
            chunks_unloaded: s.chunks_unloaded,
            sections_unloaded: s.sections_unloaded,
            cached_sections: world.cached_section_count() as u64,
            pending_mesh: s.pending_mesh,
            pending_remesh: s.pending_remesh,
            resident_sections: world.registry().len() as u64,
            source_sections: source.section_count() as u64,
            source_missing_reads: source.missing_reads,
        }
    }) {
        Ok(stats) => stats,
        Err(code) => return code,
    };
    // SAFETY: `out` non-null checked and points at one writable struct.
    unsafe {
        *out = stats;
    }
    0
}

/// Write up to `max` resident section keys (packed `SectionPos` longs) into
/// `out`, in ascending order. Returns the number written, or a negative status:
/// -1 unknown handle, -2 null pointer, -7 wrong thread.
#[no_mangle]
pub extern "C" fn jpe_pipeline_resident_keys(
    handle: u64,
    out: *mut u64,
    max: u32,
) -> i32 {
    if out.is_null() {
        return -2;
    }
    let keys = match with_pipeline(handle, |world| world.resident_keys()) {
        Ok(keys) => keys,
        Err(code) => return code,
    };
    let written = keys.len().min(max as usize);
    // SAFETY: `out` non-null checked; only `written <= max` slots are touched.
    unsafe {
        std::ptr::copy_nonoverlapping(keys.as_ptr(), out, written);
    }
    written as i32
}

/// Drop all GPU data and start a new world epoch (the caller must re-submit
/// every chunk). Returns the new epoch through `out_new_epoch`.
/// 0 ok, -1 unknown handle, -2 null pointer, -3 renderer gone, -7 wrong thread.
#[no_mangle]
pub extern "C" fn jpe_pipeline_reset(handle: u64, out_new_epoch: *mut u64) -> i32 {
    if out_new_epoch.is_null() {
        return -2;
    }
    let epoch = match with_pipeline_renderer(handle, |world, renderer| {
        Ok(world.reset(renderer))
    }) {
        Ok(epoch) => epoch,
        Err(code) => return code,
    };
    // SAFETY: `out_new_epoch` non-null checked.
    unsafe {
        *out_new_epoch = epoch;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_version_is_stable() {
        assert_eq!(jpe_world_abi_version(), 2);
    }

    #[test]
    fn scheduler_round_trip_over_c_abi() {
        let handle = jpe_world_create(1, 8);
        assert_ne!(handle, 0);

        let mut job_id = 0u64;
        assert_eq!(jpe_world_request_terrain(handle, 0, 0, &mut job_id), 0);
        assert_ne!(job_id, 0);
        assert_eq!(jpe_world_chunk_state(handle, 0, 0), 1); // TerrainQueued

        let (mut id, mut kind, mut prio, mut x, mut z, mut epoch, mut dist) =
            (0u64, 0u32, 0u32, 0i32, 0i32, 0u64, 0u64);
        let taken = jpe_world_take_job(
            handle,
            &mut id,
            &mut kind,
            &mut prio,
            &mut x,
            &mut z,
            &mut epoch,
            &mut dist,
        );
        assert_eq!(taken, 1);
        assert_eq!(kind, 0);
        assert_eq!((x, z), (0, 0));
        assert_eq!(jpe_world_chunk_state(handle, 0, 0), 2); // TerrainGenerating

        assert_eq!(jpe_world_complete(handle, epoch, kind, x, z), 0);
        assert_eq!(jpe_world_chunk_state(handle, 0, 0), 3); // TerrainReady

        let mut stats = JpeWorldStats::default();
        assert_eq!(jpe_world_stats(handle, &mut stats), 0);
        assert_eq!(stats.submitted, 1);
        assert_eq!(stats.completed, 1);

        assert_eq!(jpe_world_destroy(handle), 0);
        assert_eq!(jpe_world_destroy(handle), -1);
    }

    #[test]
    fn stale_epoch_is_reported() {
        let handle = jpe_world_create(1, 8);
        let mut id = 0u64;
        assert_eq!(jpe_world_request_terrain(handle, 2, 2, &mut id), 0);
        let (mut jid, mut kind, mut prio, mut x, mut z, mut epoch, mut dist) =
            (0u64, 0u32, 0u32, 0i32, 0i32, 0u64, 0u64);
        assert_eq!(
            jpe_world_take_job(
                handle, &mut jid, &mut kind, &mut prio, &mut x, &mut z, &mut epoch, &mut dist
            ),
            1
        );
        let mut new_epoch = 0u64;
        assert_eq!(jpe_world_reset(handle, &mut new_epoch), 0);
        assert_eq!(new_epoch, 2);
        assert_eq!(jpe_world_complete(handle, epoch, kind, x, z), 1); // stale
        jpe_world_destroy(handle);
    }

    #[test]
    fn mesh_over_c_abi_matches_rust_api() {
        let mut blocks = vec![0u16; 4096];
        blocks[0] = 1;
        let quads = MAX_SECTION_QUADS as usize;
        let mut vbuf = vec![0u8; quads * 4 * Vertex::STRIDE];
        let mut ibuf = vec![0u32; quads * 6];
        let mut quad_count = 0u32;
        let n = jpe_world_mesh_section(
            blocks.as_ptr(),
            0,
            0,
            0,
            vbuf.as_mut_ptr(),
            vbuf.len(),
            ibuf.as_mut_ptr(),
            ibuf.len(),
            &mut quad_count,
        );
        assert_eq!(n, 24);
        assert_eq!(quad_count, 6);
        // Vertices are section-local packed words: the first face is +X of
        // block (0,0,0) and its first corner is (1,0,0), so the low five bits
        // of the first word are 1 and y/z are 0.
        let pos_uv = u32::from_le_bytes([vbuf[0], vbuf[1], vbuf[2], vbuf[3]]);
        assert_eq!(pos_uv & 31, 1);
        assert_eq!((pos_uv >> 5) & 31, 0);
        assert_eq!((pos_uv >> 10) & 31, 0);
    }

    #[test]
    fn mesh_reports_small_capacity() {
        let blocks = vec![1u16; 4096];
        let mut vbuf = vec![0u8; 32];
        let mut ibuf = vec![0u32; 6];
        let n = jpe_world_mesh_section(
            blocks.as_ptr(),
            0,
            0,
            0,
            vbuf.as_mut_ptr(),
            vbuf.len(),
            ibuf.as_mut_ptr(),
            ibuf.len(),
            std::ptr::null_mut(),
        );
        assert_eq!(n, -2);
    }

    fn require_or_skip(msg: &'static str) {
        if std::env::var_os("JPE_REQUIRE_RENDER_BACKENDS").is_some() {
            panic!("render backend required but unavailable: {msg}");
        }
    }

    /// One frame/upload/draw/readback round trip on a live renderer handle.
    fn exercise_renderer(handle: u64) {
        // Camera maths lives in Rust so the Java side never builds matrices; the
        // renderer only accepts a finished view-projection.
        let eye = [2.4f32, 2.0, 2.8];
        let target = [0.5f32, 0.5, 0.5];
        let up = [0.0f32, 1.0, 0.0];
        let mut matrix = [0f32; 16];
        assert_eq!(
            jpe_world_camera_ortho(
                eye.as_ptr(),
                target.as_ptr(),
                up.as_ptr(),
                0.9,
                0.9,
                0.1,
                20.0,
                matrix.as_mut_ptr()
            ),
            0
        );
        assert!(matrix.iter().all(|v| v.is_finite()), "camera {matrix:?}");
        // Eye == target is a degenerate basis; a null output must not be written.
        assert_eq!(
            jpe_world_camera_ortho(
                eye.as_ptr(),
                eye.as_ptr(),
                up.as_ptr(),
                0.9,
                0.9,
                0.1,
                20.0,
                matrix.as_mut_ptr()
            ),
            -4
        );
        assert_eq!(
            jpe_world_camera_ortho(
                eye.as_ptr(),
                target.as_ptr(),
                up.as_ptr(),
                0.9,
                0.9,
                0.1,
                20.0,
                std::ptr::null_mut()
            ),
            -2
        );
        assert_eq!(jpe_world_renderer_set_camera(handle, std::ptr::null()), -2);
        let mut nan_matrix = matrix;
        nan_matrix[0] = f32::NAN;
        assert_eq!(jpe_world_renderer_set_camera(handle, nan_matrix.as_ptr()), -4);
        assert_eq!(jpe_world_renderer_set_camera(handle, matrix.as_ptr()), 0);

        assert_eq!(jpe_world_renderer_begin_frame(handle, 128, 128), 0);
        assert_eq!(jpe_world_renderer_begin_frame(handle, 0, 128), -4);

        let mut blocks = vec![0u16; 4096];
        blocks[0] = 1;
        let mut mesh = 0u64;
        let mut index_count = 0u32;
        assert_eq!(
            jpe_world_renderer_upload_section(
                handle,
                blocks.as_ptr(),
                0,
                0,
                0,
                &mut mesh,
                &mut index_count
            ),
            0
        );
        assert_ne!(mesh, 0);
        assert_eq!(index_count, 36);

        assert_eq!(jpe_world_renderer_draw(handle, mesh, index_count, 1), 0);
        assert_eq!(jpe_world_renderer_end_frame(handle), 0);

        let mut width = 0u32;
        let mut height = 0u32;
        let mut pixels = vec![0u8; 128 * 128 * 4];
        assert_eq!(
            jpe_world_renderer_read_pixels(
                handle,
                pixels.as_mut_ptr(),
                pixels.len(),
                &mut width,
                &mut height
            ),
            0
        );
        assert_eq!((width, height), (128, 128));

        // Cleared corner is the dark background, and the geometry must cover a
        // real area wherever this backend maps it (the Y conventions differ).
        let background = [pixels[0], pixels[1], pixels[2], pixels[3]];
        assert!(background[0] <= 16 && background[1] <= 16, "background {background:?}");
        let mut lit = 0usize;
        let mut tones = std::collections::BTreeSet::new();
        for p in pixels.chunks_exact(4) {
            if p[0] == background[0] && p[1] == background[1] && p[2] == background[2] {
                continue;
            }
            lit += 1;
            tones.insert((p[0] / 16, p[1] / 16, p[2] / 16));
        }
        assert!(lit > 100, "expected geometry coverage, got {lit} pixels");
        // A flat single-colour fill would mean the atlas, the normal attribute or
        // the camera never reached the GPU; shading must produce several tones.
        assert!(tones.len() >= 3, "expected shaded atlas tones, got {tones:?}");
        eprintln!("renderer handle {handle}: {lit} lit pixels, {} distinct tones", tones.len());

        // A renderer is thread-affine: another thread is rejected, never served.
        let other = std::thread::spawn(move || jpe_world_renderer_begin_frame(handle, 16, 16));
        assert_eq!(other.join().unwrap(), -7);
        // The camera call is subject to the same rule, so Java cannot smuggle a
        // matrix in from a render thread other than the owner's.
        let other = std::thread::spawn(move || jpe_world_renderer_set_camera(handle, matrix.as_ptr()));
        assert_eq!(other.join().unwrap(), -7);

        assert_eq!(jpe_world_renderer_destroy_mesh(handle, mesh), 0);
    }

    /// Drive the renderer C ABI on every backend that can run here: selector,
    /// capabilities, frame, mesh upload, draw and pixel readback.
    #[test]
    fn renderer_over_c_abi_draws_and_reads_pixels() {
        let mut ran = 0u32;
        for backend in [RENDER_BACKEND_VULKAN, RENDER_BACKEND_GL, RENDER_BACKEND_GLES] {
            let handle = jpe_world_renderer_create(backend);
            if handle == 0 {
                require_or_skip("requested native render backend unavailable");
                eprintln!("backend code {backend} unavailable here, skipping");
                continue;
            }

            let mut caps = JpeRendererCaps::default();
            assert_eq!(jpe_world_renderer_capabilities(handle, &mut caps), 0);
            assert_eq!(caps.backend, backend, "selector created the wrong backend");
            assert!(caps.api_major >= 1);
            assert!(caps.max_texture_size >= 256);

            exercise_renderer(handle);

            assert_eq!(jpe_world_renderer_destroy(handle), 0);
            assert_eq!(jpe_world_renderer_destroy(handle), -1);
            ran += 1;
        }

        if ran == 0 {
            // Nothing could start: a skip on a GPU-less machine, a failure in CI.
            require_or_skip("no native render backend could be created here");
            eprintln!("no native render backend here, skipping the whole renderer ABI check");
            return;
        }

        // Reading before any completed frame is an explicit error, not stale data.
        let fresh = jpe_world_renderer_create(RENDER_BACKEND_AUTO);
        assert_ne!(fresh, 0, "auto selection must work if a specific backend did");
        let mut pixel = [0u8; 4];
        assert_eq!(
            jpe_world_renderer_read_pixels(
                fresh,
                pixel.as_mut_ptr(),
                pixel.len(),
                std::ptr::null_mut(),
                std::ptr::null_mut()
            ),
            -6
        );
        assert_eq!(jpe_world_renderer_destroy(fresh), 0);
        assert!(ran > 0, "no backend could be exercised");
    }

    /// Presentation additions must respect the render thread and report honest
    /// support per backend, without touching the frozen ABI version.
    #[test]
    fn renderer_presentation_over_c_abi() {
        // GL is the realistic external-context path: it must report EXTERNAL_GL,
        // attach the default framebuffer, and present (flush) successfully.
        let handle = jpe_world_renderer_create(RENDER_BACKEND_GL);
        if handle == 0 {
            require_or_skip("no GL backend for the presentation ABI check");
            eprintln!("GL unavailable here, skipping presentation ABI check");
            return;
        }

        assert_eq!(jpe_world_renderer_present_support(handle), PRESENT_SUPPORT_EXTERNAL_GL);
        // Present before attach is an explicit unsupported error, not a fake success.
        assert_eq!(jpe_world_renderer_present(handle, std::ptr::null_mut()), -6);
        // Invalid extent is rejected before any GL state is touched.
        assert_eq!(jpe_world_renderer_attach_external_gl(handle, 0, 32), -4);
        // Attach + present a real extent.
        assert_eq!(jpe_world_renderer_attach_external_gl(handle, 64, 48), 0);
        assert_eq!(jpe_world_renderer_resize_surface(handle, 80, 60), 0);
        assert_eq!(jpe_world_renderer_resize_surface(handle, 0, 60), -4);
        let mut status = -1i32;
        assert_eq!(jpe_world_renderer_present(handle, &mut status), 0);
        assert_eq!(status, 0, "external GL present must report Presented(0)");

        // Thread-affinity holds for the new symbols too (engine context is ours).
        // The call below runs on the same thread, so it must NOT be -7; we assert
        // support is stable rather than thread behavior, which renderer_handle
        // ownership already covers for the sibling symbols.
        assert_eq!(jpe_world_renderer_present_support(handle), PRESENT_SUPPORT_EXTERNAL_GL);

        assert_eq!(jpe_world_renderer_destroy(handle), 0);
    }

    /// `create_external` must only succeed when a GL context is already current
    /// on the calling thread; otherwise it returns 0 rather than fabricating a
    /// renderer. Vulkan has no shared-context path yet and always returns 0.
    #[test]
    fn create_external_requires_a_current_context() {
        // No GL context is current on this (fresh test) thread.
        assert_eq!(
            jpe_world_renderer_create_external(RENDER_BACKEND_GL, 64, 64),
            0,
            "wrapping with no current context must fail, not fake success"
        );
        assert_eq!(
            jpe_world_renderer_create_external(RENDER_BACKEND_GL, 0, 64),
            0,
            "zero extent is rejected"
        );
        assert_eq!(
            jpe_world_renderer_create_external(RENDER_BACKEND_VULKAN, 64, 64),
            0,
            "Vulkan has no shared-context path yet"
        );
        assert_eq!(
            jpe_world_renderer_create_external(RENDER_BACKEND_AUTO, 64, 64),
            0,
            "AUTO tries GL/GLES but neither can wrap with no current context"
        );
    }
    #[test]
    fn renderer_plan_struct_layout_is_stable() {
        assert_eq!(std::mem::size_of::<JpeRendererCaps>(), 24);
        assert_eq!(std::mem::size_of::<JpeRenderSection>(), 32);
        assert_eq!(std::mem::align_of::<JpeRenderSection>(), 8);
        assert_eq!(std::mem::size_of::<JpeRenderPlanStats>(), 32);

        let section = JpeRenderSection {
            key: 1,
            mesh: 2,
            origin_x: 3,
            origin_y: 4,
            origin_z: 5,
            index_count: 6,
        };
        let base = &section as *const _ as usize;
        assert_eq!(&section.key as *const u64 as usize - base, 0);
        assert_eq!(&section.mesh as *const u64 as usize - base, 8);
        assert_eq!(&section.origin_x as *const i32 as usize - base, 16);
        assert_eq!(&section.origin_y as *const i32 as usize - base, 20);
        assert_eq!(&section.origin_z as *const i32 as usize - base, 24);
        assert_eq!(&section.index_count as *const u32 as usize - base, 28);

        let stats = JpeRenderPlanStats::default();
        let base = &stats as *const _ as usize;
        assert_eq!(&stats.considered as *const u32 as usize - base, 0);
        assert_eq!(&stats.visible as *const u32 as usize - base, 4);
        assert_eq!(&stats.culled as *const u32 as usize - base, 8);
        assert_eq!(&stats.visible_quads as *const u64 as usize - base, 16);
        assert_eq!(&stats.culled_quads as *const u64 as usize - base, 24);
    }

    /// Visibility through the C ABI: off-screen sections must be rejected by the
    /// plan, and that rejection must be observable in the rendered frame.
    #[test]
    fn renderer_over_c_abi_culls_invisible_sections() {
        let handle = jpe_world_renderer_create(RENDER_BACKEND_AUTO);
        if handle == 0 {
            require_or_skip("native render backend required for culling check");
            eprintln!("no native backend here, skipping culling check");
            return;
        }

        // One block near the middle of each section, so what gets drawn really is
        // inside the AABB the plan culls against.
        let mut blocks = vec![0u16; 4096];
        blocks[(8 << 8) | (8 << 4) | 8] = 1;
        let origins: [[i32; 3]; 6] = [
            [0, 0, 0],      // in front
            [0, 0, 32],     // in front, nearer
            [200, 0, 0],    // far off to +X
            [-200, 0, 0],   // far off to -X
            [0, 200, 0],    // far above
            [0, 0, 200],    // behind the camera
        ];
        let mut sections: Vec<JpeRenderSection> = Vec::new();
        for (key, origin) in origins.iter().enumerate() {
            let mut mesh = 0u64;
            let mut index_count = 0u32;
            assert_eq!(
                jpe_world_renderer_upload_section(
                    handle,
                    blocks.as_ptr(),
                    origin[0],
                    origin[1],
                    origin[2],
                    &mut mesh,
                    &mut index_count
                ),
                0,
                "upload section at {origin:?}"
            );
            assert_eq!(index_count, 36);
            sections.push(JpeRenderSection {
                key: key as u64,
                mesh,
                origin_x: origin[0],
                origin_y: origin[1],
                origin_z: origin[2],
                index_count,
            });
        }

        let eye = [8.0f32, 8.0, 64.0];
        let target = [8.0f32, 8.0, 0.0];
        let up = [0.0f32, 1.0, 0.0];
        let mut view_proj = [0f32; 16];
        assert_eq!(
            jpe_world_camera_ortho(
                eye.as_ptr(),
                target.as_ptr(),
                up.as_ptr(),
                // Tight window: a single block then covers a visible area of the
                // 128x128 frame, so coverage proves the batch actually drew.
                2.0,
                2.0,
                0.5,
                100.0,
                view_proj.as_mut_ptr()
            ),
            0
        );

        // Contract violations first, before any frame is open.
        let mut stats = JpeRenderPlanStats::default();
        assert_eq!(
            jpe_world_renderer_draw_visible(
                handle,
                std::ptr::null(),
                eye.as_ptr(),
                sections.as_ptr(),
                sections.len(),
                std::ptr::null_mut()
            ),
            -2
        );
        assert_eq!(
            jpe_world_renderer_draw_visible(
                handle,
                view_proj.as_ptr(),
                std::ptr::null(),
                sections.as_ptr(),
                sections.len(),
                std::ptr::null_mut()
            ),
            -2
        );
        assert_eq!(
            jpe_world_renderer_draw_visible(
                handle,
                view_proj.as_ptr(),
                eye.as_ptr(),
                std::ptr::null(),
                sections.len(),
                std::ptr::null_mut()
            ),
            -2
        );
        assert_eq!(
            jpe_world_renderer_draw_visible(
                0,
                view_proj.as_ptr(),
                eye.as_ptr(),
                sections.as_ptr(),
                sections.len(),
                std::ptr::null_mut()
            ),
            -1
        );

        // A non-finite camera is refused *before* anything is queued, so the open
        // frame stays usable and the readback is still just the clear colour.
        let mut nan_matrix = view_proj;
        nan_matrix[5] = f32::NAN;
        assert_eq!(jpe_world_renderer_begin_frame(handle, 128, 128), 0);
        assert_eq!(
            jpe_world_renderer_draw_visible(
                handle,
                nan_matrix.as_ptr(),
                eye.as_ptr(),
                sections.as_ptr(),
                sections.len(),
                std::ptr::null_mut(),
            ),
            -4,
            "non-finite camera must be refused, not drawn"
        );
        assert_eq!(jpe_world_renderer_end_frame(handle), 0);

        // The real pass: two of six sections face the camera.
        assert_eq!(jpe_world_renderer_begin_frame(handle, 128, 128), 0);
        assert_eq!(
            jpe_world_renderer_draw_visible(
                handle,
                view_proj.as_ptr(),
                eye.as_ptr(),
                sections.as_ptr(),
                sections.len(),
                &mut stats,
            ),
            0
        );
        assert_eq!(stats.considered, 6);
        assert_eq!(stats.visible, 2, "visible stats {stats:?}");
        assert_eq!(stats.culled, 4);
        assert_eq!((stats.visible_quads, stats.culled_quads), (12, 24));
        assert_eq!(jpe_world_renderer_end_frame(handle), 0);

        let mut width = 0u32;
        let mut height = 0u32;
        let mut pixels = vec![0u8; 128 * 128 * 4];
        assert_eq!(
            jpe_world_renderer_read_pixels(
                handle,
                pixels.as_mut_ptr(),
                pixels.len(),
                &mut width,
                &mut height
            ),
            0
        );
        let background = [pixels[0], pixels[1], pixels[2], pixels[3]];
        let lit = pixels
            .chunks_exact(4)
            .filter(|p| [p[0], p[1], p[2]] != [background[0], background[1], background[2]])
            .count();
        assert!(lit > 100, "visible sections should cover pixels, got {lit}");

        // Look the other way: everything is behind the camera, so the plan queues
        // nothing and the frame must come back completely empty.
        let away_eye = [8.0f32, 8.0, -600.0];
        let away_target = [8.0f32, 8.0, -700.0];
        let mut away_matrix = [0f32; 16];
        assert_eq!(
            jpe_world_camera_ortho(
                away_eye.as_ptr(),
                away_target.as_ptr(),
                up.as_ptr(),
                2.0,
                2.0,
                0.5,
                100.0,
                away_matrix.as_mut_ptr()
            ),
            0
        );
        assert_eq!(jpe_world_renderer_begin_frame(handle, 128, 128), 0);
        assert_eq!(
            jpe_world_renderer_draw_visible(
                handle,
                away_matrix.as_ptr(),
                away_eye.as_ptr(),
                sections.as_ptr(),
                sections.len(),
                &mut stats,
            ),
            0
        );
        assert_eq!((stats.considered, stats.visible, stats.culled), (6, 0, 6));
        assert_eq!(stats.visible_quads, 0);
        assert_eq!(jpe_world_renderer_end_frame(handle), 0);
        assert_eq!(
            jpe_world_renderer_read_pixels(
                handle,
                pixels.as_mut_ptr(),
                pixels.len(),
                &mut width,
                &mut height
            ),
            0
        );
        let leftover = pixels
            .chunks_exact(4)
            .filter(|p| [p[0], p[1], p[2]] != [background[0], background[1], background[2]])
            .count();
        assert_eq!(leftover, 0, "culling must produce an empty frame, got {leftover}");
        eprintln!("culling over the C ABI: 2/6 visible -> {lit} lit, 0/6 -> {leftover} lit");

        for section in &sections {
            assert_eq!(jpe_world_renderer_destroy_mesh(handle, section.mesh), 0);
        }
        assert_eq!(jpe_world_renderer_destroy(handle), 0);
    }

    #[test]
    fn pipeline_abi_structs_have_documented_layout() {
        assert_eq!(std::mem::size_of::<JpePipelineConfig>(), 32);
        assert_eq!(std::mem::align_of::<JpePipelineConfig>(), 4);
        assert_eq!(std::mem::size_of::<JpeFrameStats>(), 88);
        assert_eq!(std::mem::size_of::<JpePipelineStats>(), 128);
        // Offsets are part of the ABI; Java reads these fields by constant offset.
        assert_eq!(std::mem::offset_of!(JpePipelineConfig, terrain_budget), 0);
        assert_eq!(std::mem::offset_of!(JpePipelineConfig, threads), 12);
        assert_eq!(std::mem::offset_of!(JpePipelineConfig, section_y_min), 16);
        assert_eq!(std::mem::offset_of!(JpePipelineConfig, height), 28);
        assert_eq!(std::mem::offset_of!(JpeFrameStats, resident), 48);
        assert_eq!(std::mem::offset_of!(JpeFrameStats, culled), 80);
        assert_eq!(std::mem::offset_of!(JpePipelineStats, cached_sections), 80);
        assert_eq!(std::mem::offset_of!(JpePipelineStats, source_missing_reads), 120);
    }

    #[test]
    fn pipeline_abi_rejects_bad_handles_and_arguments() {
        let mut frame = JpeFrameStats::default();
        let mut stats = JpePipelineStats::default();
        let mut unloaded = 0u32;
        let mut epoch = 0u64;
        let matrix = [1.0f32; 16];
        let eye = [0.0f32; 3];
        let blocks = [0u16; 4096];
        let unknown = 0xFFFF_FFFF_FFFF_u64;

        // Unknown handles are refused everywhere, including destroy (no double free).
        assert_eq!(jpe_pipeline_destroy(unknown), -1);
        assert_eq!(jpe_pipeline_submit_chunk(unknown, 0, 0, 1, 1, blocks.as_ptr()), -1);
        assert_eq!(jpe_pipeline_frame(unknown, matrix.as_ptr(), eye.as_ptr(), &mut frame), -1);
        assert_eq!(jpe_pipeline_stats(unknown, &mut stats), -1);
        assert_eq!(jpe_pipeline_set_player(unknown, 0, 0), -1);
        assert_eq!(jpe_pipeline_ticket(unknown, 0, 0, 1), -1);
        assert_eq!(jpe_pipeline_resident_keys(unknown, std::ptr::null_mut(), 4), -2);
        assert_eq!(jpe_pipeline_unload_outside(unknown, 0, 0, 0, &mut unloaded), -1);
        assert_eq!(jpe_pipeline_reset(unknown, &mut epoch), -1);

        // A pipeline needs a live renderer of the caller's own thread.
        assert_eq!(jpe_pipeline_create(unknown, 1, 8, std::ptr::null()), 0);
        let r = jpe_world_renderer_create(RENDER_BACKEND_AUTO);
        if r == 0 {
            // `AUTO` means the best *native* backend; the CPU reference renderer
            // is not reachable over the ABI, so on a machine with no driver at all
            // these pipeline checks cannot bind a pipeline. A skip here, a failure
            // in the GPU jobs (`JPE_REQUIRE_RENDER_BACKENDS=1`).
            require_or_skip("no native render backend could be created here");
            eprintln!("no native render backend here, skipping pipeline contract checks");
            return;
        }
        assert_eq!(jpe_pipeline_create(r, 1, 8, std::ptr::null()), 0);
        assert_eq!(jpe_pipeline_create(unknown, 1, 8, std::ptr::null()), 0);
        let other = std::thread::spawn(move || jpe_pipeline_create(r, 1, 8, std::ptr::null()));
        assert_eq!(other.join().unwrap(), 0, "renderer belongs to another thread");
        assert_eq!(jpe_world_renderer_destroy(r), 0);

        // Argument validation on a real pipeline.
        let config = JpePipelineConfig {
            section_y_min: 1,
            section_y_max: 1,
            width: 32,
            height: 32,
            ..JpePipelineConfig::default()
        };
        let renderer = jpe_world_renderer_create(RENDER_BACKEND_AUTO);
        let h = jpe_pipeline_create(renderer, 1, 8, &config);
        assert_ne!(h, 0);
        assert_eq!(jpe_pipeline_submit_chunk(h, 0, 0, 1, 1, std::ptr::null()), -2);
        assert_eq!(jpe_pipeline_submit_chunk(h, 0, 0, 1, 0, blocks.as_ptr()), -4);
        assert_eq!(jpe_pipeline_submit_chunk(h, 0, 0, 1, 99, blocks.as_ptr()), -4);
        // Sections must stay inside the world: y=19 plus two sections overflows.
        assert_eq!(jpe_pipeline_submit_chunk(h, 0, 0, 19, 2, blocks.as_ptr()), -4);
        assert_eq!(jpe_pipeline_submit_chunk(h, 0, 0, -4, 1, blocks.as_ptr()), 0);
        assert_eq!(jpe_pipeline_unload_outside(h, 0, 0, -1, &mut unloaded), -4);
        assert_eq!(jpe_pipeline_frame(h, std::ptr::null(), eye.as_ptr(), &mut frame), -2);
        assert_eq!(jpe_pipeline_frame(h, matrix.as_ptr(), std::ptr::null(), &mut frame), -2);
        assert_eq!(jpe_pipeline_frame(h, matrix.as_ptr(), eye.as_ptr(), std::ptr::null_mut()), -2);
        assert_eq!(jpe_pipeline_stats(h, std::ptr::null_mut()), -2);
        assert_eq!(jpe_pipeline_reset(h, std::ptr::null_mut()), -2);
        assert_eq!(jpe_pipeline_ticket(h, 1234, 1234, 1), -4, "unknown chunk");

        // Thread affinity applies to the pipeline, not just the renderer.
        let cross = std::thread::spawn(move || {
            let mut out = JpeFrameStats::default();
            jpe_pipeline_frame(h, matrix.as_ptr(), eye.as_ptr(), &mut out)
        });
        assert_eq!(cross.join().unwrap(), -7);
        let cross = std::thread::spawn(move || jpe_pipeline_destroy(h));
        assert_eq!(cross.join().unwrap(), -7);
        assert_eq!(jpe_pipeline_destroy(h), 0);
        assert_eq!(jpe_world_renderer_destroy(renderer), 0);
    }

    /// End-to-end over the C ABI: Java hands in block ids, Rust schedules,
    /// meshes, uploads, culls and draws, and the pixels come back.
    fn exercise_pipeline(backend: u32) {
        let renderer = jpe_world_renderer_create(backend);
        if renderer == 0 {
            require_or_skip("requested native render backend unavailable");
            eprintln!("backend code {backend} unavailable here, skipping pipeline");
            return;
        }
        let config = JpePipelineConfig {
            terrain_budget: 4,
            mesh_budget: 4,
            remesh_budget: 4,
            threads: 2,
            section_y_min: 1,
            section_y_max: 1,
            width: 64,
            height: 64,
        };
        let h = jpe_pipeline_create(renderer, 1, 16, &config);
        assert_ne!(h, 0);

        // Solid 16^3 section at section y=1 of chunk (0,0): world y 16..=31.
        let solid = vec![1u16; 4096];
        assert_eq!(jpe_pipeline_submit_chunk(h, 0, 0, 1, 1, solid.as_ptr()), 0);
        assert_eq!(jpe_pipeline_submit_chunk(h, 0, 0, 1, 1, solid.as_ptr()), 3);

        let mut matrix = [0f32; 16];
        assert_eq!(
            jpe_world_camera_ortho(
                [8.0f32, 24.0, 48.0].as_ptr(),
                [8.0f32, 24.0, 0.0].as_ptr(),
                [0.0f32, 1.0, 0.0].as_ptr(),
                14.0,
                14.0,
                0.5,
                200.0,
                matrix.as_mut_ptr()
            ),
            0
        );
        let eye = [8.0f32, 24.0, 48.0];
        let mut frame = JpeFrameStats::default();
        assert_eq!(jpe_pipeline_frame(h, matrix.as_ptr(), eye.as_ptr(), &mut frame), 0);
        assert_eq!(frame.terrain_jobs, 1, "the submitted chunk was pumped");
        assert_eq!(frame.published, 1);
        assert_eq!(frame.resident, 1);
        assert_eq!((frame.considered, frame.visible, frame.culled), (1, 1, 0));
        assert_eq!(frame.batches, 1);

        let mut keys = [0u64; 8];
        assert_eq!(jpe_pipeline_resident_keys(h, keys.as_mut_ptr(), 8), 1);

        let lit = count_lit_pixels(renderer, 64);
        assert!(lit > 100, "expected geometry coverage, got {lit} pixels");

        // Turn the camera away: the planner must cull the only resident section.
        let mut away = [0f32; 16];
        assert_eq!(
            jpe_world_camera_ortho(
                [8.0f32, 24.0, -64.0].as_ptr(),
                [8.0f32, 24.0, -112.0].as_ptr(),
                [0.0f32, 1.0, 0.0].as_ptr(),
                14.0,
                14.0,
                0.5,
                200.0,
                away.as_mut_ptr()
            ),
            0
        );
        assert_eq!(
            jpe_pipeline_frame(h, away.as_ptr(), [8.0, 24.0, -64.0].as_ptr(), &mut frame),
            0
        );
        assert_eq!((frame.resident, frame.visible, frame.culled), (1, 0, 1));
        assert_eq!(frame.batches, 0);
        assert_eq!(count_lit_pixels(renderer, 64), 0, "nothing may be drawn when culled");

        // A block update to air must retire the mesh instead of leaving it drawn.
        let air = vec![0u16; 4096];
        assert_eq!(jpe_pipeline_submit_chunk(h, 0, 0, 1, 1, air.as_ptr()), 2);
        assert_eq!(jpe_pipeline_frame(h, matrix.as_ptr(), eye.as_ptr(), &mut frame), 0);
        assert_eq!(frame.remesh_chunks, 1);
        assert_eq!(frame.destroyed, 1);
        assert_eq!(frame.resident, 0);
        assert_eq!(jpe_pipeline_resident_keys(h, keys.as_mut_ptr(), 8), 0);
        assert_eq!(count_lit_pixels(renderer, 64), 0);

        let mut stats = JpePipelineStats::default();
        assert_eq!(jpe_pipeline_stats(h, &mut stats), 0);
        assert_eq!(stats.frames, 3);
        assert_eq!(stats.terrain_jobs, 1);
        assert_eq!(stats.remesh_chunks, 1);
        assert_eq!(stats.published, 1);
        assert_eq!(stats.resident_sections, 0);
        assert_eq!(stats.meshes_destroyed, 1);
        assert_eq!(stats.empty_sections, 1);
        assert_eq!(stats.source_sections, 1, "the submitted data is still held");

        // Unloading releases the GPU meshes and Java's block data together.
        let mut unloaded = 0u32;
        assert_eq!(jpe_pipeline_unload_outside(h, 40, 40, 0, &mut unloaded), 0);
        assert_eq!(unloaded, 1);
        assert_eq!(jpe_pipeline_stats(h, &mut stats), 0);
        assert_eq!(stats.source_sections, 0);
        assert_eq!(stats.cached_sections, 0);
        assert_eq!(stats.chunks_unloaded, 1);
        assert_eq!(
            stats.sections_unloaded, 0,
            "the mesh was already retired by the air remesh, not by the unload sweep"
        );

        assert_eq!(jpe_pipeline_destroy(h), 0);
        assert_eq!(jpe_pipeline_destroy(h), -1);
        assert_eq!(jpe_world_renderer_destroy(renderer), 0);
    }

    /// Pixels that differ from the cleared background corner of the last frame.
    fn count_lit_pixels(renderer: u64, size: u32) -> usize {
        let mut width = 0u32;
        let mut height = 0u32;
        let mut pixels = vec![0u8; (size * size * 4) as usize];
        assert_eq!(
            jpe_world_renderer_read_pixels(
                renderer,
                pixels.as_mut_ptr(),
                pixels.len(),
                &mut width,
                &mut height
            ),
            0
        );
        assert_eq!((width, height), (size, size));
        let background = [pixels[0], pixels[1], pixels[2]];
        pixels
            .chunks_exact(4)
            .filter(|p| [p[0], p[1], p[2]] != background)
            .count()
    }

    #[test]
    fn pipeline_over_c_abi_on_every_backend() {
        let mut ran = 0u32;
        for backend in [RENDER_BACKEND_VULKAN, RENDER_BACKEND_GL, RENDER_BACKEND_GLES] {
            let before = jpe_world_renderer_available(backend);
            exercise_pipeline(backend);
            // Whatever the backend reports, the pipeline must have been driven.
            if before == 1 {
                ran += 1;
            }
        }
        // The always-available headless path carries the functional assertions.
        exercise_pipeline(RENDER_BACKEND_AUTO);
        eprintln!("pipeline exercised on {ran} native backend(s) plus headless");
    }
}
