//! Vulkan backend: Skia Ganesh on a `VK_KHR_wayland_surface` swapchain per window.
//!
//! The driver's WSI owns buffer sharing with the compositor (dmabuf) and the sync with it.
//! Present mode is MAILBOX when offered, else FIFO: frames are already paced by
//! `wl_surface.frame`, so the WSI must not throttle a second time (see `present_mode`).
//!
//! Semaphores: each swapchain image owns a `rendered` semaphore (Skia signals, present waits)
//! and an `acquired` one, swapped in from a spare after `vkAcquireNextImageKHR` returns its
//! index. Re-acquiring an image proves its previous present (and so the GPU work that waited
//! on its old `acquired` semaphore) finished, which makes the swap safe without fences.
//!
//! `vkCreateInstance` (loader, layer and driver discovery) takes 100-200 ms: the backend is
//! made off the render thread, after the app's first frame (see the parent module).

use std::{
    ffi::{CStr, c_void},
    io,
    mem::ManuallyDrop,
    ptr,
};

use ash::{Device, Entry, Instance, khr, vk, vk::Handle};
use skia_safe::{
    Canvas, Color, ColorType,
    gpu::{
        DirectContext, FlushInfo, SemaphoresSubmitted, SurfaceOrigin, backend_render_targets,
        backend_semaphores, direct_contexts, surfaces, vk as skvk,
    },
    surface::BackendSurfaceAccess,
};
use wayland_client::{Proxy, protocol::wl_surface::WlSurface};

use super::{Backend, shaders::ShaderCache};
use crate::display::import::{self, Importer};

type Created = Result<(Entry, Instance), String>;

fn create_instance() -> Created {
    // SAFETY: loads the system Vulkan loader; its entry points follow the Vulkan ABI.
    let entry = unsafe { Entry::load() }.map_err(|e| e.to_string())?;
    let app = vk::ApplicationInfo::default()
        .application_name(c"droiduin")
        .api_version(vk::API_VERSION_1_1);
    let exts = [
        khr::surface::NAME.as_ptr(),
        khr::wayland_surface::NAME.as_ptr(),
    ];
    let info = vk::InstanceCreateInfo::default()
        .application_info(&app)
        .enabled_extension_names(&exts);
    // SAFETY: valid create info.
    let instance = unsafe { entry.create_instance(&info, None) }.map_err(|e| e.to_string())?;
    Ok((entry, instance))
}

fn vk_err(e: vk::Result) -> io::Error {
    io::Error::other(format!("vulkan: {e}"))
}

/// Device-level handles, split from the windows so both can be borrowed at once.
struct Gpu {
    _entry: Entry,
    instance: Instance,
    surface_fn: khr::surface::Instance,
    wayland_fn: khr::wayland_surface::Instance,
    swapchain_fn: khr::swapchain::Device,
    physical: vk::PhysicalDevice,
    device: Device,
    queue: vk::Queue,
    family: u32,
    /// `VK_KHR_incremental_present`: damage rects reach the compositor.
    incremental: bool,
    display: *mut c_void,
}

pub(super) struct Vulkan {
    windows: Vec<Option<Window>>,
    /// Dropped by hand in `Drop`, after the windows and before the device.
    context: ManuallyDrop<DirectContext>,
    gpu: Gpu,
    rects: Vec<vk::RectLayerKHR>,
    /// Outlives the context (dropped by hand in `Drop`).
    shaders: ShaderCache,
    /// Imports decoder pictures, where the device has the extensions for it.
    importer: Option<import::vulkan::Importer>,
}

struct Window {
    surface: vk::SurfaceKHR,
    swapchain: vk::SwapchainKHR,
    /// Requested size the swapchain was built for.
    size: (i32, i32),
    images: Vec<Image>,
    spare: vk::Semaphore,
    current: Option<u32>,
    /// Suboptimal or out of date: rebuild before the next acquire.
    stale: bool,
}

struct Image {
    skia: skia_safe::Surface,
    acquired: vk::Semaphore,
    rendered: vk::Semaphore,
}

impl Vulkan {
    /// Instance, device and Skia context for `display` (`wl_display*`). Returns the backend
    /// and a device description for the log.
    pub(super) fn new(display: *mut c_void) -> Result<(Vulkan, String), String> {
        let (entry, instance) = create_instance()?;
        // The instance is destroyed on every error path below, while `entry` still holds the
        // loader: dropping the last `Entry` unloads it, and the destroy would jump into freed code.
        // SAFETY: `instance` was created above and nothing else uses it yet.
        unsafe { Self::with_instance(&entry, instance, display) }.map_err(|err| {
            let (instance, e) = *err;
            // SAFETY: every child object was destroyed before the error was returned.
            unsafe { instance.destroy_instance(None) };
            e
        })
    }

    /// # Safety
    /// `instance` comes from `entry` and is unused elsewhere. On error it is handed back with
    /// no children left.
    unsafe fn with_instance(
        entry: &Entry,
        instance: Instance,
        display: *mut c_void,
    ) -> Result<(Vulkan, String), Box<(Instance, String)>> {
        let wayland_fn = khr::wayland_surface::Instance::new(entry, &instance);
        let picked = unsafe { pick_device(&instance, &wayland_fn, display) };
        let Some((physical, family, name, driver)) = picked else {
            return Err(Box::new((instance, "no GPU can present to Wayland".into())));
        };
        // SAFETY: `physical` is a valid handle from this instance.
        let available =
            unsafe { instance.enumerate_device_extension_properties(physical) }.unwrap_or_default();
        let has = |n: &CStr| {
            available
                .iter()
                .any(|e| e.extension_name_as_c_str() == Ok(n))
        };
        let incremental = has(khr::incremental_present::NAME);
        let mut dev_exts = vec![khr::swapchain::NAME];
        if incremental {
            dev_exts.push(khr::incremental_present::NAME);
        }
        // Decoder pictures are imported as dmabufs where the device can (`display::import`).
        let imports = import::vulkan::supported(&available);
        if imports {
            dev_exts.extend(import::vulkan::EXTENSIONS);
        }
        let ext_ptrs: Vec<_> = dev_exts.iter().map(|n| n.as_ptr()).collect();
        let priority = [1.0];
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&priority)];
        let info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queues)
            .enabled_extension_names(&ext_ptrs);
        // SAFETY: valid create info for a device of this instance.
        let device = match unsafe { instance.create_device(physical, &info, None) } {
            Ok(d) => d,
            Err(e) => return Err(Box::new((instance, format!("vkCreateDevice: {e}")))),
        };
        // SAFETY: the family was created with one queue.
        let queue = unsafe { device.get_device_queue(family, 0) };
        let shaders = ShaderCache::open("vulkan", &format!("{name} {driver:#x}"));

        let context = {
            let get_proc = |of: skvk::GetProcOf| -> *const c_void {
                // SAFETY: Skia passes valid handles of this instance/device and NUL-terminated names.
                let f = unsafe {
                    match of {
                        skvk::GetProcOf::Instance(i, name) => {
                            entry.get_instance_proc_addr(vk::Instance::from_raw(i as u64), name)
                        }
                        skvk::GetProcOf::Device(d, name) => (instance
                            .fp_v1_0()
                            .get_device_proc_addr)(
                            vk::Device::from_raw(d as u64), name
                        ),
                    }
                };
                f.map_or(ptr::null(), |f| f as *const c_void)
            };
            let ext_names: Vec<&str> = dev_exts.iter().filter_map(|n| n.to_str().ok()).collect();
            // SAFETY: the handles outlive the context: `Drop` releases the context first.
            let backend = unsafe {
                skvk::BackendContext::new_builder(
                    instance.handle().as_raw() as _,
                    physical.as_raw() as _,
                    device.handle().as_raw() as _,
                    (queue.as_raw() as _, family as usize),
                    &get_proc,
                    Some(skvk::Version::new(1, 1, 0)),
                )
                .with_extensions(&["VK_KHR_surface", "VK_KHR_wayland_surface"], &ext_names)
                .build()
            };
            direct_contexts::make_vulkan(&backend, &shaders.options())
        };
        let Some(context) = context else {
            // SAFETY: nothing was created on the device.
            unsafe { device.destroy_device(None) };
            return Err(Box::new((
                instance,
                "Skia rejected the Vulkan device".into(),
            )));
        };
        let surface_fn = khr::surface::Instance::new(entry, &instance);
        let swapchain_fn = khr::swapchain::Device::new(&instance, &device);
        let importer = imports.then(|| import::vulkan::Importer::new(&instance, physical, &device));
        let gpu = Gpu {
            // Keeps the loader loaded until `Drop` has destroyed the instance.
            _entry: entry.clone(),
            instance,
            surface_fn,
            wayland_fn,
            swapchain_fn,
            physical,
            device,
            queue,
            family,
            incremental,
            display,
        };
        let vulkan = Vulkan {
            windows: Vec::new(),
            context: ManuallyDrop::new(context),
            gpu,
            rects: Vec::with_capacity(8),
            shaders,
            importer,
        };
        Ok((vulkan, name))
    }
}

/// The best GPU with a graphics queue that can present to `display`: discrete first, then
/// integrated, then virtual. CPU implementations are skipped (GL or raster do better there).
/// Returns it with its queue family, a description and its driver version.
///
/// # Safety
/// `display` is a live `wl_display*`.
unsafe fn pick_device(
    instance: &Instance,
    wayland: &khr::wayland_surface::Instance,
    display: *mut c_void,
) -> Option<(vk::PhysicalDevice, u32, String, u32)> {
    // SAFETY (whole body): handles come from `instance`; `display` is live per the contract.
    let devices = unsafe { instance.enumerate_physical_devices() }.ok()?;
    let mut best: Option<(u32, vk::PhysicalDevice, u32, vk::PhysicalDeviceProperties)> = None;
    for pd in devices {
        let props = unsafe { instance.get_physical_device_properties(pd) };
        let rank = match props.device_type {
            vk::PhysicalDeviceType::DISCRETE_GPU => 3,
            vk::PhysicalDeviceType::INTEGRATED_GPU => 2,
            vk::PhysicalDeviceType::VIRTUAL_GPU => 1,
            _ => continue,
        };
        if props.api_version < vk::API_VERSION_1_1 || best.is_some_and(|b| b.0 >= rank) {
            continue;
        }
        let families = unsafe { instance.get_physical_device_queue_family_properties(pd) };
        let family = (0..families.len() as u32).find(|&i| {
            families[i as usize]
                .queue_flags
                .contains(vk::QueueFlags::GRAPHICS)
                && unsafe {
                    wayland.get_physical_device_wayland_presentation_support(
                        pd,
                        i,
                        &mut *display.cast::<vk::wl_display>(),
                    )
                }
        });
        if let Some(family) = family {
            best = Some((rank, pd, family, props));
        }
    }
    let (_, pd, family, props) = best?;
    let v = props.api_version;
    let name = format!(
        "{} (Vulkan {}.{}.{})",
        props
            .device_name_as_c_str()
            .unwrap_or(c"?")
            .to_string_lossy(),
        vk::api_version_major(v),
        vk::api_version_minor(v),
        vk::api_version_patch(v)
    );
    Some((pd, family, name, props.driver_version))
}

/// MAILBOX never blocks in present or acquire, so `wl_surface.frame` stays the only throttle.
/// FIFO (always offered) is the fallback; on Wayland it waits for the compositor inside the WSI.
fn present_mode(modes: &[vk::PresentModeKHR]) -> vk::PresentModeKHR {
    if modes.contains(&vk::PresentModeKHR::MAILBOX) {
        vk::PresentModeKHR::MAILBOX
    } else {
        vk::PresentModeKHR::FIFO
    }
}

/// Wayland reports `currentExtent = 0xFFFFFFFF` (the client picks the size); other platforms
/// dictate it. The request is clamped to the surface limits.
fn swap_extent(caps: &vk::SurfaceCapabilitiesKHR, width: i32, height: i32) -> vk::Extent2D {
    if caps.current_extent.width != u32::MAX {
        return caps.current_extent;
    }
    let (min, max) = (caps.min_image_extent, caps.max_image_extent);
    vk::Extent2D {
        width: (width.max(1) as u32).clamp(min.width, max.width.max(min.width)),
        height: (height.max(1) as u32).clamp(min.height, max.height.max(min.height)),
    }
}

/// One image on screen, one queued, one to draw: at least three, within the surface limits
/// (`max_image_count == 0` means no limit).
fn image_count(caps: &vk::SurfaceCapabilitiesKHR) -> u32 {
    let want = caps.min_image_count.max(3);
    match caps.max_image_count {
        0 => want,
        max => want.min(max),
    }
}

/// An 8-bit UNORM format Skia renders to directly; values are sRGB-encoded as on Android.
fn pick_format(formats: &[vk::SurfaceFormatKHR]) -> Option<(vk::SurfaceFormatKHR, ColorType)> {
    let wanted = [
        (vk::Format::B8G8R8A8_UNORM, ColorType::BGRA8888),
        (vk::Format::R8G8B8A8_UNORM, ColorType::RGBA8888),
    ];
    wanted.into_iter().find_map(|(format, ct)| {
        formats
            .iter()
            .find(|f| f.format == format && f.color_space == vk::ColorSpaceKHR::SRGB_NONLINEAR)
            .map(|&f| (f, ct))
    })
}

impl Gpu {
    fn semaphore(&self) -> io::Result<vk::Semaphore> {
        // SAFETY: plain semaphore on a live device.
        unsafe {
            self.device
                .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
        }
        .map_err(vk_err)
    }
}

impl Window {
    fn new(gpu: &Gpu, surface: &WlSurface) -> io::Result<Window> {
        let info = vk::WaylandSurfaceCreateInfoKHR::default()
            .display(gpu.display.cast())
            .surface(surface.id().as_ptr().cast());
        // SAFETY: both pointers are live libwayland objects: the render thread draws only
        // windows not yet removed, and drops this Vulkan surface (`Backend::remove`) before
        // the retired `wl_surface`.
        let vk_surface =
            unsafe { gpu.wayland_fn.create_wayland_surface(&info, None) }.map_err(vk_err)?;
        let destroy = || unsafe { gpu.surface_fn.destroy_surface(vk_surface, None) };
        // SAFETY: handles from this instance.
        let supported = unsafe {
            gpu.surface_fn
                .get_physical_device_surface_support(gpu.physical, gpu.family, vk_surface)
        };
        if supported != Ok(true) {
            destroy();
            return Err(io::Error::other("vulkan: queue cannot present to surface"));
        }
        // A WSI that reports support but offers no usable format or present mode fails at the
        // first swapchain; catch it here, before the window commits to Vulkan.
        // SAFETY: handles from this instance.
        let (formats, modes) = unsafe {
            (
                gpu.surface_fn
                    .get_physical_device_surface_formats(gpu.physical, vk_surface),
                gpu.surface_fn
                    .get_physical_device_surface_present_modes(gpu.physical, vk_surface),
            )
        };
        if formats.ok().and_then(|f| pick_format(&f)).is_none()
            || !modes.is_ok_and(|m| !m.is_empty())
        {
            destroy();
            return Err(io::Error::other(
                "vulkan: surface offers no 8-bit format or present mode",
            ));
        }
        let spare = gpu.semaphore().inspect_err(|_| destroy())?;
        Ok(Window {
            surface: vk_surface,
            swapchain: vk::SwapchainKHR::null(),
            size: (0, 0),
            images: Vec::new(),
            spare,
            current: None,
            stale: true,
        })
    }

    fn drop_images(&mut self, gpu: &Gpu) {
        for img in self.images.drain(..) {
            drop(img.skia);
            // SAFETY: the caller waited for the device to go idle.
            unsafe {
                gpu.device.destroy_semaphore(img.acquired, None);
                gpu.device.destroy_semaphore(img.rendered, None);
            }
        }
    }

    /// (Re)creates the swapchain at `width × height`. Runs on resize and after
    /// suboptimal/out-of-date, so a device-wide idle wait is acceptable.
    fn rebuild(
        &mut self,
        gpu: &Gpu,
        context: &mut DirectContext,
        width: i32,
        height: i32,
    ) -> io::Result<()> {
        context.flush_submit_and_sync_cpu().ok();
        // SAFETY (whole body): handles are live and belong to `gpu`; the device is idle before
        // old images and the old swapchain are destroyed.
        unsafe { gpu.device.device_wait_idle() }.map_err(vk_err)?;
        let sf = &gpu.surface_fn;
        let caps =
            unsafe { sf.get_physical_device_surface_capabilities(gpu.physical, self.surface) }
                .map_err(vk_err)?;
        let formats = unsafe { sf.get_physical_device_surface_formats(gpu.physical, self.surface) }
            .map_err(vk_err)?;
        let modes =
            unsafe { sf.get_physical_device_surface_present_modes(gpu.physical, self.surface) }
                .map_err(vk_err)?;
        let (format, color_type) =
            pick_format(&formats).ok_or_else(|| io::Error::other("vulkan: no 8-bit format"))?;
        let mode = present_mode(&modes);
        let extent = swap_extent(&caps, width, height);
        let usage = (vk::ImageUsageFlags::COLOR_ATTACHMENT
            | vk::ImageUsageFlags::TRANSFER_SRC
            | vk::ImageUsageFlags::TRANSFER_DST)
            & caps.supported_usage_flags;
        let alpha = if caps
            .supported_composite_alpha
            .contains(vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED)
        {
            vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED
        } else {
            vk::CompositeAlphaFlagsKHR::OPAQUE
        };
        let count = image_count(&caps);
        let info = vk::SwapchainCreateInfoKHR::default()
            .surface(self.surface)
            .min_image_count(count)
            .image_format(format.format)
            .image_color_space(format.color_space)
            .image_extent(extent)
            .image_array_layers(1)
            .image_usage(usage)
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
            .pre_transform(caps.current_transform)
            .composite_alpha(alpha)
            .present_mode(mode)
            .clipped(true)
            .old_swapchain(self.swapchain);
        let swapchain =
            unsafe { gpu.swapchain_fn.create_swapchain(&info, None) }.map_err(vk_err)?;
        self.drop_images(gpu);
        if self.swapchain.is_null() {
            if crate::run::verbose() {
                eprintln!(
                    "I/droiduin: vulkan swapchain {color_type:?} {}, {count} images, incremental present {}",
                    if mode == vk::PresentModeKHR::MAILBOX {
                        "MAILBOX"
                    } else {
                        "FIFO"
                    },
                    gpu.incremental
                );
            }
        } else {
            unsafe { gpu.swapchain_fn.destroy_swapchain(self.swapchain, None) };
        }
        self.swapchain = swapchain;
        let images = unsafe { gpu.swapchain_fn.get_swapchain_images(swapchain) }.map_err(vk_err)?;
        let sk_format = match color_type {
            ColorType::BGRA8888 => skvk::Format::B8G8R8A8_UNORM,
            _ => skvk::Format::R8G8B8A8_UNORM,
        };
        for image in images {
            let mut ii = unsafe {
                skvk::ImageInfo::new(
                    image.as_raw() as _,
                    skvk::Alloc::default(),
                    skvk::ImageTiling::OPTIMAL,
                    skvk::ImageLayout::UNDEFINED,
                    sk_format,
                    1,
                    gpu.family,
                    None,
                    None,
                    None,
                )
            };
            ii.image_usage_flags = usage.as_raw();
            ii.sample_count = 1;
            let size = (extent.width as i32, extent.height as i32);
            let rt = backend_render_targets::make_vk(size, &ii);
            let skia = surfaces::wrap_backend_render_target(
                context,
                &rt,
                SurfaceOrigin::TopLeft,
                color_type,
                None,
                Some(&crate::natives::graphics::surface_props()),
            )
            .ok_or_else(|| io::Error::other("vulkan: Skia rejected swapchain image"))?;
            self.images.push(Image {
                skia,
                acquired: gpu.semaphore()?,
                rendered: gpu.semaphore()?,
            });
        }
        self.size = (width, height);
        self.stale = false;
        Ok(())
    }

    fn destroy(mut self, gpu: &Gpu) {
        self.drop_images(gpu);
        // SAFETY: the caller waited for the device to go idle.
        unsafe {
            gpu.device.destroy_semaphore(self.spare, None);
            gpu.swapchain_fn.destroy_swapchain(self.swapchain, None);
            gpu.surface_fn.destroy_surface(self.surface, None);
        }
    }
}

impl Backend for Vulkan {
    fn canvas(
        &mut self,
        window: usize,
        surface: &WlSurface,
        width: i32,
        height: i32,
        clear: Color,
    ) -> io::Result<Option<&Canvas>> {
        if self.windows.len() <= window {
            self.windows.resize_with(window + 1, || None);
        }
        let win = match &mut self.windows[window] {
            Some(w) => w,
            slot => slot.insert(Window::new(&self.gpu, surface)?),
        };
        let mut index = None;
        for _ in 0..2 {
            if win.stale || win.size != (width, height) {
                win.rebuild(&self.gpu, &mut self.context, width, height)?;
            }
            // SAFETY: live swapchain; `spare` is unsignaled (fresh, or swapped out of an image
            // whose previous frame completed).
            let acquired = unsafe {
                self.gpu.swapchain_fn.acquire_next_image(
                    win.swapchain,
                    u64::MAX,
                    win.spare,
                    vk::Fence::null(),
                )
            };
            match acquired {
                Ok((i, suboptimal)) => {
                    win.stale |= suboptimal;
                    index = Some(i);
                    break;
                }
                Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => win.stale = true,
                Err(e) => return Err(vk_err(e)),
            }
        }
        let Some(i) = index else {
            return Err(io::Error::other("vulkan: swapchain stays out of date"));
        };
        let img = &mut win.images[i as usize];
        std::mem::swap(&mut img.acquired, &mut win.spare);
        // SAFETY: the semaphore lives until the image is re-acquired (see module docs).
        let wait = unsafe { backend_semaphores::make_vk(img.acquired.as_raw() as _) };
        img.skia.wait(&[wait], false);
        win.current = Some(i);
        let canvas = img.skia.canvas();
        // Swapchain images start undefined; the frame is a full redraw.
        canvas.clear(clear);
        Ok(Some(canvas))
    }

    fn present(&mut self, window: usize, _: &WlSurface, damage: &[[i32; 4]]) -> io::Result<bool> {
        let win = self.windows[window]
            .as_mut()
            .ok_or_else(|| io::Error::other("present without canvas"))?;
        let i = win
            .current
            .take()
            .ok_or_else(|| io::Error::other("present without canvas"))?;
        let img = &mut win.images[i as usize];
        // SAFETY: `rendered` is signaled by this flush and waited on by the present below.
        let mut signal = [unsafe { backend_semaphores::make_vk(img.rendered.as_raw() as _) }];
        let mut flush = FlushInfo::default();
        // SAFETY: `signal` outlives the flush call.
        unsafe { flush.set_signal_semaphores(&mut signal) };
        let flushed = self.context.flush_surface_with_access(
            &mut img.skia,
            BackendSurfaceAccess::Present,
            &flush,
        );
        if flushed.map(|s| s == SemaphoresSubmitted::Yes) != Ok(true) {
            return Err(io::Error::other("vulkan: Skia flush failed"));
        }
        self.context.submit(None);

        self.rects.clear();
        if self.gpu.incremental {
            self.rects
                .extend(damage.iter().map(|&[x, y, w, h]| vk::RectLayerKHR {
                    offset: vk::Offset2D { x, y },
                    extent: vk::Extent2D {
                        width: w.max(0) as u32,
                        height: h.max(0) as u32,
                    },
                    layer: 0,
                }));
        }
        let region = [vk::PresentRegionKHR::default().rectangles(&self.rects)];
        let mut regions = vk::PresentRegionsKHR::default().regions(&region);
        let waits = [img.rendered];
        let swapchains = [win.swapchain];
        let indices = [i];
        let mut info = vk::PresentInfoKHR::default()
            .wait_semaphores(&waits)
            .swapchains(&swapchains)
            .image_indices(&indices);
        if !self.rects.is_empty() {
            info = info.push_next(&mut regions);
        }
        // SAFETY: the image was acquired by `canvas` and its rendering is fenced by `rendered`.
        match unsafe { self.gpu.swapchain_fn.queue_present(self.gpu.queue, &info) } {
            Ok(suboptimal) => {
                // droiduin's own present to the compositor: MAILBOX never blocks, and `wl_surface.frame`
                // is the only throttle, so this rate is the rate frames reach the screen (see swapcount).
                crate::swapcount::tick();
                win.stale |= suboptimal;
                Ok(true)
            }
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                win.stale = true;
                Ok(false)
            }
            Err(e) => Err(vk_err(e)),
        }
    }

    fn remove(&mut self, window: usize) {
        let Some(win) = self.windows.get_mut(window).and_then(Option::take) else {
            return;
        };
        self.context.flush_submit_and_sync_cpu().ok();
        // SAFETY: the window's images may still be in flight; wait before destroying them.
        unsafe { self.gpu.device.device_wait_idle().ok() };
        win.destroy(&self.gpu);
    }

    fn gpu(&mut self) -> Option<&mut DirectContext> {
        Some(&mut self.context)
    }

    fn importer(&mut self) -> Option<(&mut DirectContext, Importer<'_>)> {
        let importer = self.importer.as_ref()?;
        Some((&mut self.context, Importer::Vulkan(importer)))
    }

    fn save_shaders(&mut self) {
        if self.context.has_new_vk_pipeline_cache_data() {
            self.context.store_vk_pipeline_cache_data();
        }
        self.shaders.save();
    }
}

impl Drop for Vulkan {
    fn drop(&mut self) {
        self.context.flush_submit_and_sync_cpu().ok();
        // SAFETY: teardown in dependency order on an idle device: Skia surfaces and Vulkan
        // window objects, then the Skia context, then device and instance.
        unsafe {
            self.gpu.device.device_wait_idle().ok();
            for win in self.windows.drain(..).flatten() {
                win.destroy(&self.gpu);
            }
            ManuallyDrop::drop(&mut self.context);
            self.gpu.device.destroy_device(None);
            self.gpu.instance.destroy_instance(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(
        current: u32,
        min: u32,
        max: u32,
        min_images: u32,
        max_images: u32,
    ) -> vk::SurfaceCapabilitiesKHR {
        vk::SurfaceCapabilitiesKHR {
            current_extent: vk::Extent2D {
                width: current,
                height: current,
            },
            min_image_extent: vk::Extent2D {
                width: min,
                height: min,
            },
            max_image_extent: vk::Extent2D {
                width: max,
                height: max,
            },
            min_image_count: min_images,
            max_image_count: max_images,
            ..Default::default()
        }
    }

    #[test]
    fn extent_follows_request_on_wayland_and_surface_elsewhere() {
        let wayland = caps(u32::MAX, 1, 16384, 2, 0);
        let e = swap_extent(&wayland, 1920, 1280);
        assert_eq!((e.width, e.height), (1920, 1280));
        let e = swap_extent(&wayland, 0, 99999);
        assert_eq!((e.width, e.height), (1, 16384));
        let fixed = caps(800, 1, 16384, 2, 0);
        assert_eq!(swap_extent(&fixed, 1920, 1280).width, 800);
    }

    #[test]
    fn image_count_wants_three_within_limits() {
        assert_eq!(image_count(&caps(0, 0, 0, 2, 0)), 3);
        assert_eq!(image_count(&caps(0, 0, 0, 4, 0)), 4);
        assert_eq!(image_count(&caps(0, 0, 0, 1, 2)), 2);
    }

    #[test]
    fn mailbox_preferred_fifo_fallback() {
        use vk::PresentModeKHR as M;
        assert!(present_mode(&[M::FIFO, M::MAILBOX]) == M::MAILBOX);
        assert!(present_mode(&[M::FIFO, M::IMMEDIATE]) == M::FIFO);
    }
}
