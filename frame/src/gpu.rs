//! Vulkan side of the Frame client: import decoded NV12 frames (DMABUFs from the iris decoder)
//! with zero copies, convert them to RGBA with a Y'CbCr-conversion sampler, and hand the result
//! to SteamVR (`SetOverlayTexture`).

#![allow(dead_code)]

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::fd::{IntoRawFd, OwnedFd};

use anyhow::{Context, Result, anyhow, bail};
use ash::vk::{self, Handle};
use tracing::{debug, info};

use crate::openvr::sys::VRVulkanTextureData_t;

const DRM_FORMAT_MOD_LINEAR: u64 = 0;
const NV12: vk::Format = vk::Format::G8_B8R8_2PLANE_420_UNORM;
pub const OUT_FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;
const OUT_RING: usize = 3;
const MAX_IMPORTS: u32 = 32;

static VERT: &[u8] = include_bytes!("../shaders/fullscreen.vert.spv");
static FRAG: &[u8] = include_bytes!("../shaders/nv12.frag.spv");
static CAMERA_FRAG: &[u8] = include_bytes!("../shaders/camera.frag.spv");
pub static SURROUND_FRAG: &[u8] = include_bytes!("../shaders/surround.frag.spv");

/// What a Converter draws with.
#[derive(Clone, Copy)]
pub struct Style {
    frag: &'static [u8],
    push_size: u32,
    model: vk::SamplerYcbcrModelConversion,
    range: vk::SamplerYcbcrRange,
    ring: usize,
}

impl Style {
    /// Decoded video: BT.709 narrow range, scaled to the target.
    pub const VIDEO: Style = Style {
        frag: FRAG,
        push_size: 8,
        model: vk::SamplerYcbcrModelConversion::YCBCR_709,
        range: vk::SamplerYcbcrRange::ITU_NARROW,
        ring: OUT_RING,
    };
    /// A colour camera's picture, projected onto a window zone (shaders/camera.frag): BT.601
    /// full range, as camera ISPs write it. Several zones share one, so a longer ring.
    pub const CAMERA: Style = Style {
        frag: CAMERA_FRAG,
        push_size: 112,
        model: vk::SamplerYcbcrModelConversion::YCBCR_601,
        range: vk::SamplerYcbcrRange::ITU_FULL,
        ring: 8,
    };
}

pub struct Gpu {
    _entry: ash::Entry,
    pub instance: ash::Instance,
    pub pdev: vk::PhysicalDevice,
    pub device: ash::Device,
    pub queue: vk::Queue,
    pub queue_family: u32,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    ext_fd: ash::khr::external_memory_fd::Device,
}

fn find_memory_type(
    props: &vk::PhysicalDeviceMemoryProperties,
    bits: u32,
    want: vk::MemoryPropertyFlags,
) -> Result<u32> {
    (0..props.memory_type_count)
        .find(|&i| {
            bits & (1 << i) != 0 && props.memory_types[i as usize].property_flags.contains(want)
        })
        .ok_or_else(|| anyhow!("no memory type for bits {bits:#x} with {want:?}"))
}

/// Copies RGBA pixels into GPU-readable memory, on any thread: for an 8K photo that copy is
/// most of the upload (tens of ms), so it's done next to the decoding, off the main loop.
#[derive(Clone)]
pub struct Stager {
    device: ash::Device,
    mem_props: vk::PhysicalDeviceMemoryProperties,
}

/// RGBA pixels in a GPU-readable buffer, and the image they're for (made here too: allocating
/// 128 MB of GPU memory takes ~10 ms). Freed when dropped.
pub struct Staged {
    device: ash::Device,
    buf: vk::Buffer,
    mem: vk::DeviceMemory,
    /// Until it's handed to a painter.
    image: Option<Target>,
    pub width: u32,
    pub height: u32,
}

impl Stager {
    pub fn stage(&self, width: u32, height: u32, rgba: &[u8]) -> Result<Staged> {
        anyhow::ensure!(rgba.len() == (width * height * 4) as usize, "wrong picture size");
        let d = &self.device;
        unsafe {
            let buf = d.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(rgba.len() as u64)
                    .usage(vk::BufferUsageFlags::TRANSFER_SRC),
                None,
            )?;
            let req = d.get_buffer_memory_requirements(buf);
            let mem = find_memory_type(
                &self.mem_props,
                req.memory_type_bits,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            )
            .and_then(|mt| {
                Ok(d.allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(req.size)
                        .memory_type_index(mt),
                    None,
                )?)
            });
            let mem = match mem {
                Ok(m) => m,
                Err(e) => {
                    d.destroy_buffer(buf, None);
                    return Err(e);
                }
            };
            let mut staged = Staged {
                device: d.clone(),
                buf,
                mem,
                image: None,
                width,
                height,
            };
            d.bind_buffer_memory(buf, mem, 0)?;
            let p = d.map_memory(mem, 0, rgba.len() as u64, vk::MemoryMapFlags::empty())? as *mut u8;
            std::ptr::copy_nonoverlapping(rgba.as_ptr(), p, rgba.len());
            d.unmap_memory(mem);
            staged.image = Some(create_image_on(
                d,
                &self.mem_props,
                width,
                height,
                vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
            )?);
            Ok(staged)
        }
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        unsafe {
            self.device.destroy_buffer(self.buf, None);
            self.device.free_memory(self.mem, None);
            if let Some(t) = self.image.take() {
                self.device.destroy_image_view(t.view, None);
                self.device.destroy_image(t.image, None);
                self.device.free_memory(t.memory, None);
            }
        }
    }
}

fn cstrings(v: &[String]) -> Vec<CString> {
    v.iter()
        .map(|s| CString::new(s.as_str()).unwrap())
        .collect()
}

impl Gpu {
    /// `extra_instance`: extensions SteamVR needs; `extra_device`: called with the chosen
    /// physical device to get SteamVR's device extensions.
    pub fn new(
        extra_instance: &[String],
        extra_device: impl FnOnce(vk::PhysicalDevice) -> Vec<String>,
    ) -> Result<Self> {
        let entry = unsafe { ash::Entry::load() }.context("load Vulkan")?;
        let app = vk::ApplicationInfo::default()
            .application_name(c"frame-display")
            .api_version(vk::API_VERSION_1_3);
        let iexts = cstrings(extra_instance);
        let iext_ptrs: Vec<_> = iexts.iter().map(|c| c.as_ptr()).collect();
        let instance = unsafe {
            entry.create_instance(
                &vk::InstanceCreateInfo::default()
                    .application_info(&app)
                    .enabled_extension_names(&iext_ptrs),
                None,
            )
        }
        .context("vkCreateInstance")?;

        let pdev = unsafe { instance.enumerate_physical_devices()? }
            .into_iter()
            .next()
            .context("no Vulkan device")?;
        let props = unsafe { instance.get_physical_device_properties(pdev) };
        let name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        let queue_family = unsafe { instance.get_physical_device_queue_family_properties(pdev) }
            .iter()
            .position(|q| q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            .context("no graphics queue")? as u32;

        let mut dexts: Vec<String> = [
            "VK_KHR_external_memory_fd",
            "VK_EXT_external_memory_dma_buf",
            "VK_EXT_image_drm_format_modifier",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        for e in extra_device(pdev) {
            if !dexts.contains(&e) {
                dexts.push(e);
            }
        }
        let dexts_c = cstrings(&dexts);
        let dext_ptrs: Vec<_> = dexts_c.iter().map(|c| c.as_ptr()).collect();
        let prio = [1.0f32];
        let qinfo = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(queue_family)
            .queue_priorities(&prio)];
        let mut f11 = vk::PhysicalDeviceVulkan11Features::default().sampler_ycbcr_conversion(true);
        let mut f13 = vk::PhysicalDeviceVulkan13Features::default()
            .dynamic_rendering(true)
            .synchronization2(true);
        let device = unsafe {
            instance.create_device(
                pdev,
                &vk::DeviceCreateInfo::default()
                    .queue_create_infos(&qinfo)
                    .enabled_extension_names(&dext_ptrs)
                    .push_next(&mut f11)
                    .push_next(&mut f13),
                None,
            )
        }
        .context("vkCreateDevice")?;
        let queue = unsafe { device.get_device_queue(queue_family, 0) };
        let mem_props = unsafe { instance.get_physical_device_memory_properties(pdev) };
        let ext_fd = ash::khr::external_memory_fd::Device::new(&instance, &device);
        info!("gpu: {name}, device extensions: {}", dexts.join(" "));
        Ok(Gpu {
            _entry: entry,
            instance,
            pdev,
            device,
            queue,
            queue_family,
            mem_props,
            ext_fd,
        })
    }

    fn memory_type(&self, bits: u32, want: vk::MemoryPropertyFlags) -> Result<u32> {
        find_memory_type(&self.mem_props, bits, want)
    }

    /// For staging a big picture on another thread (see `Stager`).
    pub fn stager(&self) -> Stager {
        Stager {
            device: self.device.clone(),
            mem_props: self.mem_props,
        }
    }

    pub fn physical_device_raw(&self) -> *mut std::ffi::c_void {
        self.pdev.as_raw() as *mut _
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        unsafe {
            self.device.device_wait_idle().ok();
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

/// A decoded frame imported from a DMABUF.
struct Imported {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    set: vk::DescriptorSet,
    initialised: bool,
}

/// An RGBA image handed to SteamVR.
pub struct Target {
    pub image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
}

/// Where the planes sit in the decoder's single-plane NV12 buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nv12Layout {
    pub coded_width: u32,
    pub coded_height: u32,
    pub stride: u32,
    pub uv_offset: u32,
}

pub struct Converter {
    conv: vk::SamplerYcbcrConversion,
    sampler: vk::Sampler,
    dsl: vk::DescriptorSetLayout,
    pool: vk::DescriptorPool,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    cmd_pool: vk::CommandPool,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    targets: Vec<Target>,
    next: usize,
    imports: HashMap<(u32, u32), Imported>,
    generation: u32,
    style: Style,
    /// Output (visible) size.
    pub width: u32,
    pub height: u32,
}

impl Converter {
    pub fn new(gpu: &Gpu, width: u32, height: u32) -> Result<Self> {
        Self::with_style(gpu, width, height, Style::VIDEO)
    }

    pub fn with_style(gpu: &Gpu, width: u32, height: u32, style: Style) -> Result<Self> {
        let d = &gpu.device;
        unsafe {
            let conv = d.create_sampler_ycbcr_conversion(
                &vk::SamplerYcbcrConversionCreateInfo::default()
                    .format(NV12)
                    .ycbcr_model(style.model)
                    .ycbcr_range(style.range)
                    .x_chroma_offset(vk::ChromaLocation::MIDPOINT)
                    .y_chroma_offset(vk::ChromaLocation::MIDPOINT)
                    .chroma_filter(vk::Filter::LINEAR),
                None,
            )?;
            let mut conv_info = vk::SamplerYcbcrConversionInfo::default().conversion(conv);
            let sampler = d.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::LINEAR)
                    .min_filter(vk::Filter::LINEAR)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .push_next(&mut conv_info),
                None,
            )?;
            let samplers = [sampler];
            let binding = [vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT)
                .immutable_samplers(&samplers)];
            let dsl = d.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&binding),
                None,
            )?;
            // Y'CbCr samplers may use up to 3 descriptors each.
            let sizes = [vk::DescriptorPoolSize {
                ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                descriptor_count: MAX_IMPORTS * 3,
            }];
            let pool = d.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(MAX_IMPORTS)
                    .pool_sizes(&sizes)
                    .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET),
                None,
            )?;
            let push = [vk::PushConstantRange {
                stage_flags: vk::ShaderStageFlags::FRAGMENT,
                offset: 0,
                size: style.push_size,
            }];
            let dsls = [dsl];
            let layout = d.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&dsls)
                    .push_constant_ranges(&push),
                None,
            )?;
            let pipeline = create_pipeline(d, layout, style.frag)?;
            let cmd_pool = d.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(gpu.queue_family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?;
            let cmd = d.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(cmd_pool)
                    .command_buffer_count(1),
            )?[0];
            let fence = d.create_fence(&vk::FenceCreateInfo::default(), None)?;
            let mut targets = Vec::new();
            for _ in 0..style.ring {
                targets.push(create_target(gpu, width, height)?);
            }
            Ok(Converter {
                conv,
                sampler,
                dsl,
                pool,
                layout,
                pipeline,
                cmd_pool,
                cmd,
                fence,
                targets,
                next: 0,
                imports: HashMap::new(),
                generation: 0,
                style,
                width,
                height,
            })
        }
    }

    fn import(&mut self, gpu: &Gpu, fd: OwnedFd, l: &Nv12Layout) -> Result<Imported> {
        let d = &gpu.device;
        unsafe {
            let planes = [
                vk::SubresourceLayout {
                    offset: 0,
                    size: 0,
                    row_pitch: l.stride as u64,
                    array_pitch: 0,
                    depth_pitch: 0,
                },
                vk::SubresourceLayout {
                    offset: l.uv_offset as u64,
                    size: 0,
                    row_pitch: l.stride as u64,
                    array_pitch: 0,
                    depth_pitch: 0,
                },
            ];
            let mut drm = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
                .drm_format_modifier(DRM_FORMAT_MOD_LINEAR)
                .plane_layouts(&planes);
            let mut ext = vk::ExternalMemoryImageCreateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let image = d
                .create_image(
                    &vk::ImageCreateInfo::default()
                        .image_type(vk::ImageType::TYPE_2D)
                        .format(NV12)
                        .extent(vk::Extent3D {
                            width: l.coded_width,
                            height: l.coded_height,
                            depth: 1,
                        })
                        .mip_levels(1)
                        .array_layers(1)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                        .usage(vk::ImageUsageFlags::SAMPLED)
                        .sharing_mode(vk::SharingMode::EXCLUSIVE)
                        .initial_layout(vk::ImageLayout::UNDEFINED)
                        .push_next(&mut ext)
                        .push_next(&mut drm),
                    None,
                )
                .context("create NV12 image for DMABUF")?;
            let req = d.get_image_memory_requirements(image);
            let raw_fd = fd.into_raw_fd();
            let mut fdp = vk::MemoryFdPropertiesKHR::default();
            gpu.ext_fd
                .get_memory_fd_properties(
                    vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                    raw_fd,
                    &mut fdp,
                )
                .context("vkGetMemoryFdPropertiesKHR")?;
            let mt = gpu.memory_type(
                req.memory_type_bits & fdp.memory_type_bits,
                vk::MemoryPropertyFlags::empty(),
            )?;
            let mut import = vk::ImportMemoryFdInfoKHR::default()
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
                .fd(raw_fd);
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
            let memory = match d.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(mt)
                    .push_next(&mut import)
                    .push_next(&mut dedicated),
                None,
            ) {
                Ok(m) => m,
                Err(e) => {
                    libc::close(raw_fd); // Vulkan only takes ownership on success
                    d.destroy_image(image, None);
                    bail!("import DMABUF ({} bytes): {e}", req.size);
                }
            };
            d.bind_image_memory(image, memory, 0)?;
            let mut conv_info = vk::SamplerYcbcrConversionInfo::default().conversion(self.conv);
            let view = d.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(NV12)
                    .subresource_range(color_range())
                    .push_next(&mut conv_info),
                None,
            )?;
            let dsls = [self.dsl];
            let set = d.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(self.pool)
                    .set_layouts(&dsls),
            )?[0];
            let info = [vk::DescriptorImageInfo {
                sampler: vk::Sampler::null(),
                image_view: view,
                image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            }];
            d.update_descriptor_sets(
                &[vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(&info)],
                &[],
            );
            debug!(
                "gpu: imported DMABUF as {}x{} NV12 ({} bytes)",
                l.coded_width, l.coded_height, req.size
            );
            Ok(Imported {
                image,
                memory,
                view,
                set,
                initialised: false,
            })
        }
    }

    fn drop_imports(&mut self, gpu: &Gpu) {
        let d = &gpu.device;
        unsafe {
            d.device_wait_idle().ok();
            for (_, im) in self.imports.drain() {
                d.free_descriptor_sets(self.pool, &[im.set]).ok();
                d.destroy_image_view(im.view, None);
                d.destroy_image(im.image, None);
                d.free_memory(im.memory, None);
            }
        }
    }

    /// Convert decoded buffer `index` (of decoder generation `generation`) into the next RGBA
    /// target and wait for the GPU. Returns the target's index. `export` is called only the first time a buffer is seen.
    pub fn convert(
        &mut self,
        gpu: &Gpu,
        generation: u32,
        index: u32,
        layout: &Nv12Layout,
        export: impl FnOnce() -> Result<OwnedFd>,
    ) -> Result<usize> {
        let scale = [
            self.width as f32 / layout.coded_width as f32,
            self.height as f32 / layout.coded_height as f32,
        ];
        let bytes: Vec<u8> = scale.iter().flat_map(|f| f.to_ne_bytes()).collect();
        self.render(gpu, generation, index, layout, &bytes, self.height, export)
    }

    /// Draw buffer `index` into the next target with the style's shader and these push
    /// constants, into its top `rows` rows only (the rest is undefined: show it with texture
    /// bounds), and wait for the
    /// GPU. Returns the target's index.
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        gpu: &Gpu,
        generation: u32,
        index: u32,
        layout: &Nv12Layout,
        push: &[u8],
        rows: u32,
        export: impl FnOnce() -> Result<OwnedFd>,
    ) -> Result<usize> {
        let rows = rows.clamp(1, self.height);
        if generation != self.generation {
            self.drop_imports(gpu);
            self.generation = generation;
        }
        if !self.imports.contains_key(&(generation, index)) {
            let im = self.import(gpu, export()?, layout)?;
            self.imports.insert((generation, index), im);
        }
        let ti = self.next;
        self.next = (self.next + 1) % self.targets.len();
        let d = &gpu.device;
        let im = self.imports.get_mut(&(generation, index)).unwrap();
        let target = &self.targets[ti];
        unsafe {
            d.reset_command_buffer(self.cmd, vk::CommandBufferResetFlags::empty())?;
            d.begin_command_buffer(
                self.cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            let mut barriers = vec![
                vk::ImageMemoryBarrier2::default()
                    .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
                    .dst_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
                    .dst_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .image(target.image)
                    .subresource_range(color_range()),
            ];
            if !im.initialised {
                // The decoder wrote this memory outside Vulkan; a linear DMABUF keeps its contents
                // across this one-time layout change.
                barriers.push(
                    vk::ImageMemoryBarrier2::default()
                        .src_stage_mask(vk::PipelineStageFlags2::TOP_OF_PIPE)
                        .dst_stage_mask(vk::PipelineStageFlags2::FRAGMENT_SHADER)
                        .dst_access_mask(vk::AccessFlags2::SHADER_SAMPLED_READ)
                        .old_layout(vk::ImageLayout::UNDEFINED)
                        .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                        .image(im.image)
                        .subresource_range(color_range()),
                );
                im.initialised = true;
            }
            d.cmd_pipeline_barrier2(
                self.cmd,
                &vk::DependencyInfo::default().image_memory_barriers(&barriers),
            );
            let att = [vk::RenderingAttachmentInfo::default()
                .image_view(target.view)
                .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .load_op(vk::AttachmentLoadOp::DONT_CARE)
                .store_op(vk::AttachmentStoreOp::STORE)];
            let area = vk::Rect2D {
                offset: vk::Offset2D::default(),
                extent: vk::Extent2D {
                    width: self.width,
                    height: rows,
                },
            };
            d.cmd_begin_rendering(
                self.cmd,
                &vk::RenderingInfo::default()
                    .render_area(area)
                    .layer_count(1)
                    .color_attachments(&att),
            );
            d.cmd_bind_pipeline(self.cmd, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
            d.cmd_set_viewport(
                self.cmd,
                0,
                &[vk::Viewport {
                    x: 0.0,
                    y: 0.0,
                    width: self.width as f32,
                    height: rows as f32,
                    min_depth: 0.0,
                    max_depth: 1.0,
                }],
            );
            d.cmd_set_scissor(self.cmd, 0, &[area]);
            d.cmd_bind_descriptor_sets(
                self.cmd,
                vk::PipelineBindPoint::GRAPHICS,
                self.layout,
                0,
                &[im.set],
                &[],
            );
            d.cmd_push_constants(
                self.cmd,
                self.layout,
                vk::ShaderStageFlags::FRAGMENT,
                0,
                push,
            );
            d.cmd_draw(self.cmd, 3, 1, 0, 0);
            d.cmd_end_rendering(self.cmd);
            // SteamVR copies overlay textures from TRANSFER_SRC_OPTIMAL.
            let to_src = [vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
                .src_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)
                .dst_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
                .dst_access_mask(vk::AccessFlags2::TRANSFER_READ)
                .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .image(target.image)
                .subresource_range(color_range())];
            d.cmd_pipeline_barrier2(
                self.cmd,
                &vk::DependencyInfo::default().image_memory_barriers(&to_src),
            );
            d.end_command_buffer(self.cmd)?;
            let cmds = [vk::CommandBufferSubmitInfo::default().command_buffer(self.cmd)];
            d.queue_submit2(
                gpu.queue,
                &[vk::SubmitInfo2::default().command_buffer_infos(&cmds)],
                self.fence,
            )?;
            d.wait_for_fences(&[self.fence], true, 1_000_000_000)
                .context("GPU convert timed out")?;
            d.reset_fences(&[self.fence])?;
        }
        Ok(ti)
    }

    /// Texture description for `SetOverlayTexture`.
    pub fn texture_data(&self, gpu: &Gpu, target: usize) -> VRVulkanTextureData_t {
        let target = &self.targets[target];
        VRVulkanTextureData_t {
            m_nImage: target.image.as_raw(),
            m_pDevice: gpu.device.handle().as_raw() as *mut _,
            m_pPhysicalDevice: gpu.pdev.as_raw() as *mut _,
            m_pInstance: gpu.instance.handle().as_raw() as *mut _,
            m_pQueue: gpu.queue.as_raw() as *mut _,
            m_nQueueFamilyIndex: gpu.queue_family,
            m_nWidth: self.width,
            m_nHeight: self.height,
            m_nFormat: OUT_FORMAT.as_raw() as u32,
            m_nSampleCount: 1,
        }
    }

    /// Copy a target back to the CPU as RGBA (tests only).
    pub fn read_back(&self, gpu: &Gpu, target: usize) -> Result<Vec<u8>> {
        let target = &self.targets[target];
        let d = &gpu.device;
        let size = (self.width * self.height * 4) as u64;
        unsafe {
            let buf = d.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(size)
                    .usage(vk::BufferUsageFlags::TRANSFER_DST),
                None,
            )?;
            let req = d.get_buffer_memory_requirements(buf);
            let mt = gpu.memory_type(
                req.memory_type_bits,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            )?;
            let mem = d.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(mt),
                None,
            )?;
            d.bind_buffer_memory(buf, mem, 0)?;
            d.reset_command_buffer(self.cmd, vk::CommandBufferResetFlags::empty())?;
            d.begin_command_buffer(self.cmd, &vk::CommandBufferBeginInfo::default())?;
            let region = vk::BufferImageCopy::default()
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .image_extent(vk::Extent3D {
                    width: self.width,
                    height: self.height,
                    depth: 1,
                });
            d.cmd_copy_image_to_buffer(
                self.cmd,
                target.image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                buf,
                &[region],
            );
            d.end_command_buffer(self.cmd)?;
            let cmds = [vk::CommandBufferSubmitInfo::default().command_buffer(self.cmd)];
            d.queue_submit2(
                gpu.queue,
                &[vk::SubmitInfo2::default().command_buffer_infos(&cmds)],
                self.fence,
            )?;
            d.wait_for_fences(&[self.fence], true, 1_000_000_000)?;
            d.reset_fences(&[self.fence])?;
            let p = d.map_memory(mem, 0, size, vk::MemoryMapFlags::empty())? as *const u8;
            let out = std::slice::from_raw_parts(p, size as usize).to_vec();
            d.unmap_memory(mem);
            d.destroy_buffer(buf, None);
            d.free_memory(mem, None);
            Ok(out)
        }
    }

    pub fn destroy(mut self, gpu: &Gpu) {
        self.drop_imports(gpu);
        let d = &gpu.device;
        unsafe {
            for t in self.targets.drain(..) {
                d.destroy_image_view(t.view, None);
                d.destroy_image(t.image, None);
                d.free_memory(t.memory, None);
            }
            d.destroy_fence(self.fence, None);
            d.destroy_command_pool(self.cmd_pool, None);
            d.destroy_pipeline(self.pipeline, None);
            d.destroy_pipeline_layout(self.layout, None);
            d.destroy_descriptor_pool(self.pool, None);
            d.destroy_descriptor_set_layout(self.dsl, None);
            d.destroy_sampler(self.sampler, None);
            d.destroy_sampler_ycbcr_conversion(self.conv, None);
        }
    }
}

/// Draws a fragment shader (no camera or video input) into RGBA images for overlays, for Full
/// immersion's surround. Each "slot" (an overlay) has a ring of output images and one stored
/// "base" image it may sample (binding 0): the costly part (the look) is drawn into the base
/// once, and the frequent redraws (the holes) only read it. Drawing never blocks: `submit`
/// starts it, `poll` hands back the finished images. Every slot may also sample one shared
/// "panorama" (binding 1: an equirectangular photo, see `set_panorama`).
pub struct Painter {
    sampler: vk::Sampler,
    /// The panorama's: wraps around left to right.
    pano_sampler: vk::Sampler,
    pano: Target,
    /// A new panorama to copy in at the start of the next drawing, and the one being copied
    /// (kept until that drawing is done).
    pano_pending: Option<Staged>,
    pano_in_flight: Option<Staged>,
    dsl: vk::DescriptorSetLayout,
    pool: vk::DescriptorPool,
    /// Per slot: binding 0 is that slot's base.
    sets: Vec<vk::DescriptorSet>,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    cmd_pool: vk::CommandPool,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    /// Per slot: its ring of images and the next one to draw into.
    slots: Vec<(Vec<Target>, usize)>,
    /// Per slot: how many times its base was drawn; and per ring image, the base drawing it
    /// holds and where its holes are (set by `Patch`), so a patch redraws only those.
    base_gen: Vec<u64>,
    held: Vec<Vec<Option<Held>>>,
    bases: Vec<Target>,
    sizes: Vec<SlotSize>,
    /// Drawing under way: the (slot, image) pairs it ends with.
    in_flight: Option<Vec<(usize, vk::Image)>>,
    push_size: u32,
}

/// A painter slot's size: its outputs' width and height, its base's side (pixels).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SlotSize {
    pub width: u32,
    pub height: u32,
    pub base_px: u32,
}

/// A ring image's content: the base drawing it was made from, and its holes' rectangles.
type Held = (u64, Vec<[u32; 4]>);

/// Images per slot: the compositor may still be reading the last one while the next is drawn.
const PAINT_RING: usize = 3;

/// One drawing: into a slot's base (`base_px` square), or into its next output image.
pub enum Job<'a> {
    Base(usize, &'a [u8]),
    Out(usize, &'a [u8]),
    /// Like `Out`, for a drawing that differs from its base only inside these rectangles
    /// (x, y, width, height in output pixels: the holes). Each ring image remembers its
    /// holes, so when it's reused for the same base only its old and new holes are redrawn:
    /// far cheaper than `Out` when the holes are small. (Otherwise it's drawn whole.)
    Patch(usize, &'a [u8], &'a [[u32; 4]]),
    /// Like `Out`, then these rectangles (x, y, width, height) are cleared to transparent.
    Cut(usize, &'a [u8], &'a [[u32; 4]]),
}

impl Painter {
    /// `sizes`: per slot, its outputs' width and height and its base's side (pixels).
    pub fn new(gpu: &Gpu, slot_sizes: &[SlotSize], frag: &[u8], push_size: u32) -> Result<Self> {
        let slots = slot_sizes.len();
        let d = &gpu.device;
        unsafe {
            let sampler = d.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::LINEAR)
                    .min_filter(vk::Filter::LINEAR)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                None,
            )?;
            let pano_sampler = d.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::LINEAR)
                    .min_filter(vk::Filter::LINEAR)
                    .address_mode_u(vk::SamplerAddressMode::REPEAT)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                None,
            )?;
            let binding = [0, 1].map(|b| {
                vk::DescriptorSetLayoutBinding::default()
                    .binding(b)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::FRAGMENT)
            });
            let dsl = d.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&binding),
                None,
            )?;
            let sizes = [vk::DescriptorPoolSize {
                ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                descriptor_count: slots as u32 * 2,
            }];
            let pool = d.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(slots as u32)
                    .pool_sizes(&sizes),
                None,
            )?;
            let dsls = vec![dsl; slots];
            let sets = d.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(pool)
                    .set_layouts(&dsls),
            )?;
            let push = [vk::PushConstantRange {
                stage_flags: vk::ShaderStageFlags::FRAGMENT,
                offset: 0,
                size: push_size,
            }];
            let layout = d.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&dsls[..1])
                    .push_constant_ranges(&push),
                None,
            )?;
            let pipeline = create_pipeline(d, layout, frag)?;
            let cmd_pool = d.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(gpu.queue_family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?;
            let cmd = d.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(cmd_pool)
                    .command_buffer_count(1),
            )?[0];
            let fence = d.create_fence(&vk::FenceCreateInfo::default(), None)?;
            // until a photo is set: one grey pixel
            let pano = create_image(
                gpu,
                1,
                1,
                vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
            )?;
            let mut p = Painter {
                sampler,
                pano_sampler,
                pano,
                pano_pending: None,
                pano_in_flight: None,
                base_gen: Vec::new(),
                held: Vec::new(),
                dsl,
                pool,
                sets,
                layout,
                pipeline,
                cmd_pool,
                cmd,
                fence,
                slots: Vec::new(),
                bases: Vec::new(),
                sizes: slot_sizes.to_vec(),
                in_flight: None,
                push_size,
            };
            for (k, &SlotSize { width, height, base_px }) in slot_sizes.iter().enumerate() {
                let mut ring = Vec::new();
                for _ in 0..PAINT_RING {
                    ring.push(create_target(gpu, width, height)?);
                }
                p.slots.push((ring, 0));
                p.base_gen.push(0);
                p.held.push(vec![None; PAINT_RING]);
                let base = create_target(gpu, base_px, base_px)?;
                let info = [vk::DescriptorImageInfo {
                    sampler: p.sampler,
                    image_view: base.view,
                    image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                }];
                d.update_descriptor_sets(
                    &[vk::WriteDescriptorSet::default()
                        .dst_set(p.sets[k])
                        .dst_binding(0)
                        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                        .image_info(&info)],
                    &[],
                );
                p.bases.push(base);
            }
            let grey = gpu.stager().stage(1, 1, &[128, 128, 128, 255])?;
            p.set_panorama(gpu, grey)?;
            Ok(p)
        }
    }

    /// The panorama every slot may sample (binding 1): `staged` is equirectangular RGBA,
    /// sRGB-encoded like the outputs (stage it with `Gpu::stager`, off the main loop). It's
    /// copied in at the start of the next `submit`, so nothing here waits for the GPU. Call it
    /// only while not `busy`.
    pub fn set_panorama(&mut self, gpu: &Gpu, mut staged: Staged) -> Result<()> {
        anyhow::ensure!(self.in_flight.is_none(), "still drawing");
        let new = staged
            .image
            .take()
            .ok_or_else(|| anyhow!("a staged picture without its image"))?;
        let old = std::mem::replace(&mut self.pano, new);
        let d = &gpu.device;
        unsafe {
            d.destroy_image_view(old.view, None);
            d.destroy_image(old.image, None);
            d.free_memory(old.memory, None);
            let info = [vk::DescriptorImageInfo {
                sampler: self.pano_sampler,
                image_view: self.pano.view,
                image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            }];
            for &set in &self.sets {
                d.update_descriptor_sets(
                    &[vk::WriteDescriptorSet::default()
                        .dst_set(set)
                        .dst_binding(1)
                        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                        .image_info(&info)],
                    &[],
                );
            }
        }
        self.pano_pending = Some(staged);
        Ok(())
    }

    /// Copy a finished output (an image `poll` handed back) to the CPU as RGBA (tests only).
    #[cfg(test)]
    pub fn read_back(&self, gpu: &Gpu, image: u64) -> Result<Vec<u8>> {
        anyhow::ensure!(self.in_flight.is_none(), "still drawing");
        let d = &gpu.device;
        let slot = self
            .slots
            .iter()
            .position(|(ring, _)| ring.iter().any(|t| t.image.as_raw() == image))
            .ok_or_else(|| anyhow!("not one of this painter's images"))?;
        let SlotSize { width, height, .. } = self.sizes[slot];
        let size = (width * height * 4) as u64;
        unsafe {
            let buf = d.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(size)
                    .usage(vk::BufferUsageFlags::TRANSFER_DST),
                None,
            )?;
            let req = d.get_buffer_memory_requirements(buf);
            let mt = gpu.memory_type(
                req.memory_type_bits,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            )?;
            let mem = d.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(mt),
                None,
            )?;
            d.bind_buffer_memory(buf, mem, 0)?;
            d.reset_command_buffer(self.cmd, vk::CommandBufferResetFlags::empty())?;
            d.begin_command_buffer(self.cmd, &vk::CommandBufferBeginInfo::default())?;
            let region = vk::BufferImageCopy::default()
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .image_extent(vk::Extent3D {
                    width,
                    height,
                    depth: 1,
                });
            d.cmd_copy_image_to_buffer(
                self.cmd,
                vk::Image::from_raw(image),
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                buf,
                &[region],
            );
            d.end_command_buffer(self.cmd)?;
            let cmds = [vk::CommandBufferSubmitInfo::default().command_buffer(self.cmd)];
            d.queue_submit2(
                gpu.queue,
                &[vk::SubmitInfo2::default().command_buffer_infos(&cmds)],
                self.fence,
            )?;
            d.wait_for_fences(&[self.fence], true, 5_000_000_000)?;
            d.reset_fences(&[self.fence])?;
            let p = d.map_memory(mem, 0, size, vk::MemoryMapFlags::empty())? as *const u8;
            let out = std::slice::from_raw_parts(p, size as usize).to_vec();
            d.unmap_memory(mem);
            d.destroy_buffer(buf, None);
            d.free_memory(mem, None);
            Ok(out)
        }
    }

    /// Records copying a pending panorama into its image, ahead of the drawing that samples it.
    unsafe fn record_pano_copy(&mut self, gpu: &Gpu) {
        let Some(s) = self.pano_pending.take() else {
            return;
        };
        let d = &gpu.device;
        unsafe {
            let to_dst = [vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::NONE)
                .dst_stage_mask(vk::PipelineStageFlags2::COPY)
                .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .image(self.pano.image)
                .subresource_range(color_range())];
            d.cmd_pipeline_barrier2(
                self.cmd,
                &vk::DependencyInfo::default().image_memory_barriers(&to_dst),
            );
            let region = vk::BufferImageCopy::default()
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .image_extent(vk::Extent3D {
                    width: s.width,
                    height: s.height,
                    depth: 1,
                });
            d.cmd_copy_buffer_to_image(
                self.cmd,
                s.buf,
                self.pano.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[region],
            );
            let to_read = [vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::COPY)
                .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .dst_stage_mask(vk::PipelineStageFlags2::FRAGMENT_SHADER)
                .dst_access_mask(vk::AccessFlags2::SHADER_SAMPLED_READ)
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .image(self.pano.image)
                .subresource_range(color_range())];
            d.cmd_pipeline_barrier2(
                self.cmd,
                &vk::DependencyInfo::default().image_memory_barriers(&to_read),
            );
        }
        self.pano_in_flight = Some(s);
    }

    /// Drawing under way (submit waits for `poll` to hand it back).
    pub fn busy(&self) -> bool {
        self.in_flight.is_some()
    }

    /// Start drawing `jobs`, in order, without waiting for the GPU.
    pub fn submit(&mut self, gpu: &Gpu, jobs: &[Job]) -> Result<()> {
        anyhow::ensure!(self.in_flight.is_none(), "still drawing");
        let d = &gpu.device;
        let mut outs = Vec::new();
        unsafe {
            d.reset_command_buffer(self.cmd, vk::CommandBufferResetFlags::empty())?;
            d.begin_command_buffer(
                self.cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            self.record_pano_copy(gpu);
            for job in jobs {
                let (slot, push, base, patch, cut) = match *job {
                    Job::Base(s, p) => (s, p, true, None, None),
                    Job::Out(s, p) => (s, p, false, None, None),
                    Job::Patch(s, p, r) => (s, p, false, Some(r), None),
                    Job::Cut(s, p, r) => (s, p, false, None, Some(r)),
                };
                anyhow::ensure!(push.len() as u32 <= self.push_size, "push constants too big");
                // what to draw: everything, or (a patch onto an image that already holds this
                // base) only where its old holes were and its new ones are
                let mut scissors: Option<Vec<[u32; 4]>> = None;
                let (target, w, h) = if base {
                    self.base_gen[slot] += 1;
                    let b = self.sizes[slot].base_px;
                    (&self.bases[slot], b, b)
                } else {
                    let drawn = self.base_gen[slot];
                    let (ring, next) = &mut self.slots[slot];
                    let i = *next;
                    *next = (*next + 1) % ring.len();
                    let held = &mut self.held[slot][i];
                    if let (Some(new), Some((g, old))) = (patch, held.as_ref())
                        && *g == drawn
                    {
                        scissors = Some(old.iter().chain(new.iter()).copied().collect());
                    }
                    *held = patch.map(|r| (drawn, r.to_vec()));
                    let t = &ring[i];
                    outs.push((slot, t.image));
                    (t, self.sizes[slot].width, self.sizes[slot].height)
                };
                let (image, view) = (target.image, target.view);
                let area = vk::Rect2D {
                    offset: vk::Offset2D::default(),
                    extent: vk::Extent2D {
                        width: w,
                        height: h,
                    },
                };
                let to_att = [vk::ImageMemoryBarrier2::default()
                    .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
                    .src_access_mask(vk::AccessFlags2::TRANSFER_READ)
                    .dst_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
                    .dst_access_mask(
                        vk::AccessFlags2::COLOR_ATTACHMENT_READ
                            | vk::AccessFlags2::COLOR_ATTACHMENT_WRITE,
                    )
                    .old_layout(if scissors.is_some() {
                        // keep what it holds: only the scissored parts change
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL
                    } else {
                        vk::ImageLayout::UNDEFINED
                    })
                    .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .image(image)
                    .subresource_range(color_range())];
                d.cmd_pipeline_barrier2(
                    self.cmd,
                    &vk::DependencyInfo::default().image_memory_barriers(&to_att),
                );
                // the areas drawn, each its own pass with that render area: a tiled GPU then
                // loads and stores only those tiles, not the whole 2048x4096 image
                let areas: Vec<vk::Rect2D> = match &scissors {
                    None => vec![area],
                    Some(rects) => rects
                        .iter()
                        .filter_map(|&[x, y, rw, rh]| {
                            let (x, y) = (x.min(w), y.min(h));
                            let (rw, rh) = (rw.min(w - x), rh.min(h - y));
                            (rw > 0 && rh > 0).then_some(vk::Rect2D {
                                offset: vk::Offset2D {
                                    x: x as i32,
                                    y: y as i32,
                                },
                                extent: vk::Extent2D {
                                    width: rw,
                                    height: rh,
                                },
                            })
                        })
                        .collect(),
                };
                let att = [vk::RenderingAttachmentInfo::default()
                    .image_view(view)
                    .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .load_op(if scissors.is_some() {
                        vk::AttachmentLoadOp::LOAD
                    } else {
                        vk::AttachmentLoadOp::DONT_CARE
                    })
                    .store_op(vk::AttachmentStoreOp::STORE)];
                for (n, a) in areas.iter().enumerate() {
                    if n > 0 {
                        // overlapping areas: the last pass's writes before this one's loads
                        let between = [vk::MemoryBarrier2::default()
                            .src_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
                            .src_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)
                            .dst_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
                            .dst_access_mask(
                                vk::AccessFlags2::COLOR_ATTACHMENT_READ
                                    | vk::AccessFlags2::COLOR_ATTACHMENT_WRITE,
                            )];
                        d.cmd_pipeline_barrier2(
                            self.cmd,
                            &vk::DependencyInfo::default().memory_barriers(&between),
                        );
                    }
                    d.cmd_begin_rendering(
                        self.cmd,
                        &vk::RenderingInfo::default()
                            .render_area(*a)
                            .layer_count(1)
                            .color_attachments(&att),
                    );
                    d.cmd_bind_pipeline(self.cmd, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
                    d.cmd_set_viewport(
                        self.cmd,
                        0,
                        &[vk::Viewport {
                            x: 0.0,
                            y: 0.0,
                            width: w as f32,
                            height: h as f32,
                            min_depth: 0.0,
                            max_depth: 1.0,
                        }],
                    );
                    d.cmd_set_scissor(self.cmd, 0, &[*a]);
                    // (a base drawing doesn't sample: the shader's mode skips it)
                    d.cmd_bind_descriptor_sets(
                        self.cmd,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.layout,
                        0,
                        &[self.sets[slot]],
                        &[],
                    );
                    d.cmd_push_constants(
                        self.cmd,
                        self.layout,
                        vk::ShaderStageFlags::FRAGMENT,
                        0,
                        push,
                    );
                    d.cmd_draw(self.cmd, 3, 1, 0, 0);
                    if let Some(rects) = cut {
                        let clear: Vec<vk::ClearRect> = rects
                            .iter()
                            .filter(|r| r[2] > 0 && r[3] > 0)
                            .map(|&[x, y, rw, rh]| vk::ClearRect {
                                rect: vk::Rect2D {
                                    offset: vk::Offset2D {
                                        x: x as i32,
                                        y: y as i32,
                                    },
                                    extent: vk::Extent2D {
                                        width: rw.min(w.saturating_sub(x)),
                                        height: rh.min(h.saturating_sub(y)),
                                    },
                                },
                                base_array_layer: 0,
                                layer_count: 1,
                            })
                            .filter(|c| c.rect.extent.width > 0 && c.rect.extent.height > 0)
                            .collect();
                        if !clear.is_empty() {
                            d.cmd_clear_attachments(
                                self.cmd,
                                &[vk::ClearAttachment {
                                    aspect_mask: vk::ImageAspectFlags::COLOR,
                                    color_attachment: 0,
                                    clear_value: vk::ClearValue {
                                        color: vk::ClearColorValue { float32: [0.0; 4] },
                                    },
                                }],
                                &clear,
                            );
                        }
                    }
                    d.cmd_end_rendering(self.cmd);
                }
                // a base is read by the shader; an output is copied by SteamVR from
                // TRANSFER_SRC_OPTIMAL
                let (layout, stage, access) = if base {
                    (
                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                        vk::PipelineStageFlags2::FRAGMENT_SHADER,
                        vk::AccessFlags2::SHADER_SAMPLED_READ,
                    )
                } else {
                    (
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        vk::PipelineStageFlags2::ALL_COMMANDS,
                        vk::AccessFlags2::TRANSFER_READ,
                    )
                };
                let done = [vk::ImageMemoryBarrier2::default()
                    .src_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
                    .src_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)
                    .dst_stage_mask(stage)
                    .dst_access_mask(access)
                    .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .new_layout(layout)
                    .image(image)
                    .subresource_range(color_range())];
                d.cmd_pipeline_barrier2(
                    self.cmd,
                    &vk::DependencyInfo::default().image_memory_barriers(&done),
                );
            }
            d.end_command_buffer(self.cmd)?;
            let cmds = [vk::CommandBufferSubmitInfo::default().command_buffer(self.cmd)];
            d.queue_submit2(
                gpu.queue,
                &[vk::SubmitInfo2::default().command_buffer_infos(&cmds)],
                self.fence,
            )?;
        }
        self.in_flight = Some(outs);
        Ok(())
    }

    /// The drawing started by `submit`, if it's finished: each output's slot and its texture
    /// for `SetOverlayTexture`.
    pub fn poll(&mut self, gpu: &Gpu) -> Result<Option<Vec<(usize, VRVulkanTextureData_t)>>> {
        if self.in_flight.is_none() {
            return Ok(None);
        }
        let d = &gpu.device;
        if !unsafe { d.get_fence_status(self.fence) }? {
            return Ok(None);
        }
        unsafe { d.reset_fences(&[self.fence])? };
        self.pano_in_flight = None; // copied
        let outs = self.in_flight.take().unwrap_or_default();
        Ok(Some(
            outs.into_iter()
                .map(|(slot, image)| {
                    (
                        slot,
                        VRVulkanTextureData_t {
                            m_nImage: image.as_raw(),
                            m_pDevice: gpu.device.handle().as_raw() as *mut _,
                            m_pPhysicalDevice: gpu.pdev.as_raw() as *mut _,
                            m_pInstance: gpu.instance.handle().as_raw() as *mut _,
                            m_pQueue: gpu.queue.as_raw() as *mut _,
                            m_nQueueFamilyIndex: gpu.queue_family,
                            m_nWidth: self.sizes[slot].width,
                            m_nHeight: self.sizes[slot].height,
                            m_nFormat: OUT_FORMAT.as_raw() as u32,
                            m_nSampleCount: 1,
                        },
                    )
                })
                .collect(),
        ))
    }

    pub fn destroy(mut self, gpu: &Gpu) {
        let d = &gpu.device;
        unsafe {
            d.device_wait_idle().ok();
            self.pano_pending = None;
            self.pano_in_flight = None;
            let all = self
                .slots
                .drain(..)
                .flat_map(|(ring, _)| ring)
                .chain(self.bases.drain(..))
                .chain(std::iter::once(std::mem::replace(
                    &mut self.pano,
                    Target {
                        image: vk::Image::null(),
                        memory: vk::DeviceMemory::null(),
                        view: vk::ImageView::null(),
                    },
                )));
            for t in all {
                d.destroy_image_view(t.view, None);
                d.destroy_image(t.image, None);
                d.free_memory(t.memory, None);
            }
            d.destroy_fence(self.fence, None);
            d.destroy_command_pool(self.cmd_pool, None);
            d.destroy_pipeline(self.pipeline, None);
            d.destroy_pipeline_layout(self.layout, None);
            d.destroy_descriptor_pool(self.pool, None);
            d.destroy_descriptor_set_layout(self.dsl, None);
            d.destroy_sampler(self.sampler, None);
            d.destroy_sampler(self.pano_sampler, None);
        }
    }
}

fn color_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: 1,
    }
}

fn create_target(gpu: &Gpu, width: u32, height: u32) -> Result<Target> {
    create_image(
        gpu,
        width,
        height,
        vk::ImageUsageFlags::COLOR_ATTACHMENT
            | vk::ImageUsageFlags::TRANSFER_SRC
            | vk::ImageUsageFlags::TRANSFER_DST
            | vk::ImageUsageFlags::SAMPLED,
    )
}

fn create_image(
    gpu: &Gpu,
    width: u32,
    height: u32,
    usage: vk::ImageUsageFlags,
) -> Result<Target> {
    create_image_on(&gpu.device, &gpu.mem_props, width, height, usage)
}

/// `create_image` without a `Gpu`, for other threads.
fn create_image_on(
    d: &ash::Device,
    props: &vk::PhysicalDeviceMemoryProperties,
    width: u32,
    height: u32,
    usage: vk::ImageUsageFlags,
) -> Result<Target> {
    unsafe {
        let image = d.create_image(
            &vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(OUT_FORMAT)
                .extent(vk::Extent3D {
                    width,
                    height,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::OPTIMAL)
                .usage(usage)
                .initial_layout(vk::ImageLayout::UNDEFINED),
            None,
        )?;
        let req = d.get_image_memory_requirements(image);
        let mt = match find_memory_type(props, req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL) {
            Ok(mt) => mt,
            Err(e) => {
                d.destroy_image(image, None);
                return Err(e);
            }
        };
        let memory = d.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(mt),
            None,
        )?;
        d.bind_image_memory(image, memory, 0)?;
        let view = d.create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(OUT_FORMAT)
                .subresource_range(color_range()),
            None,
        )?;
        Ok(Target {
            image,
            memory,
            view,
        })
    }
}

fn shader(d: &ash::Device, spv: &[u8]) -> Result<vk::ShaderModule> {
    let words = ash::util::read_spv(&mut std::io::Cursor::new(spv))?;
    Ok(unsafe {
        d.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None)?
    })
}

fn create_pipeline(
    d: &ash::Device,
    layout: vk::PipelineLayout,
    frag: &[u8],
) -> Result<vk::Pipeline> {
    let vs = shader(d, VERT)?;
    let fs = shader(d, frag)?;
    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(vs)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(fs)
            .name(c"main"),
    ];
    let vi = vk::PipelineVertexInputStateCreateInfo::default();
    let ia = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let vp = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let rs = vk::PipelineRasterizationStateCreateInfo::default()
        .cull_mode(vk::CullModeFlags::NONE)
        .line_width(1.0);
    let ms = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let blend = [vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(vk::ColorComponentFlags::RGBA)];
    let cb = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend);
    let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let ds = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);
    let formats = [OUT_FORMAT];
    let mut rendering =
        vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&formats);
    let info = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vi)
        .input_assembly_state(&ia)
        .viewport_state(&vp)
        .rasterization_state(&rs)
        .multisample_state(&ms)
        .color_blend_state(&cb)
        .dynamic_state(&ds)
        .layout(layout)
        .push_next(&mut rendering);
    let p = unsafe { d.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None) }
        .map_err(|(_, e)| anyhow!("create pipeline: {e}"))?[0];
    unsafe {
        d.destroy_shader_module(vs, None);
        d.destroy_shader_module(fs, None);
    }
    Ok(p)
}
