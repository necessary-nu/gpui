//! IOSurface-backed BGRA pixel buffers that a wgpu device renders into and
//! `Window::paint_surface` composites, sharing memory instead of copying it.

use anyhow::{Context as _, Result};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFRetained, CFType};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetIOSurface,
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey,
    kCVPixelFormatType_32BGRA, kCVReturnSuccess,
};
use objc2_metal::{
    MTLDevice, MTLPixelFormat, MTLTextureDescriptor, MTLTextureType, MTLTextureUsage,
};
use std::collections::BTreeMap;
use std::ptr;
use std::sync::Mutex;

/// How many frames in flight sample each IOSurface, by IOSurface id.
static SAMPLED: Mutex<BTreeMap<u32, usize>> = Mutex::new(BTreeMap::new());

/// An IOSurface-backed `kCVPixelFormatType_32BGRA` pixel buffer whose memory is
/// also a `Bgra8Unorm` texture on a wgpu device using the Metal backend.
///
/// The app renders color premultiplied by alpha into [`Self::texture`] and then
/// paints [`Self::pixel_buffer`] with `Window::paint_surface`. GPUI's renderer
/// samples the buffer on its own Metal device, so the wgpu work that wrote the
/// texture must have completed before the frame that paints it is presented,
/// and must not write it again while that frame may still be drawing. Clones share
/// the same buffer and texture.
#[derive(Clone)]
pub struct WgpuSurfaceBuffer {
    pixel_buffer: CFRetained<CVPixelBuffer>,
    texture: wgpu::Texture,
}

impl WgpuSurfaceBuffer {
    /// The format of [`Self::texture`].
    pub const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;

    /// The usages of [`Self::texture`].
    pub const USAGE: wgpu::TextureUsages = wgpu::TextureUsages::RENDER_ATTACHMENT
        .union(wgpu::TextureUsages::TEXTURE_BINDING)
        .union(wgpu::TextureUsages::COPY_SRC)
        .union(wgpu::TextureUsages::COPY_DST);

    /// Allocates a `width` by `height` buffer shared with `device`, which must use
    /// wgpu's Metal backend.
    pub fn new(device: &wgpu::Device, width: u32, height: u32) -> Result<Self> {
        anyhow::ensure!(width > 0 && height > 0, "empty surface {width}x{height}");
        let pixel_buffer = new_bgra_pixel_buffer(width as usize, height as usize)?;
        let io_surface = CVPixelBufferGetIOSurface(Some(&pixel_buffer))
            .context("the BGRA pixel buffer has no IOSurface")?;

        // SAFETY: The raw device is only used to create a texture, which wgpu
        // then takes ownership of through `create_texture_from_hal`.
        let hal_device = unsafe { device.as_hal::<wgpu::hal::api::Metal>() }
            .context("the wgpu device does not use the Metal backend")?;
        let descriptor = MTLTextureDescriptor::new();
        // SAFETY: The dimensions are positive and this descriptor creates a 2D texture.
        unsafe {
            descriptor.setWidth(width as usize);
            descriptor.setHeight(height as usize);
        }
        descriptor.setTextureType(MTLTextureType::Type2D);
        descriptor.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        descriptor.setUsage(
            MTLTextureUsage::RenderTarget
                | MTLTextureUsage::ShaderRead
                | MTLTextureUsage::ShaderWrite,
        );
        let raw_texture = hal_device
            .raw_device()
            .newTextureWithDescriptor_iosurface_plane(&descriptor, &io_surface, 0)
            .context("creating a Metal texture for the IOSurface")?;
        drop(hal_device);

        // SAFETY: The texture is a 2D, single-layer, single-mip BGRA8Unorm texture of
        // `width` by `height` created on `device`'s Metal device, as the descriptor says.
        // Its contents are the IOSurface's memory, which is defined, so wgpu may treat it
        // as cleared.
        let texture = unsafe {
            let hal_texture = wgpu::hal::metal::Device::texture_from_raw(
                raw_texture,
                Self::FORMAT,
                MTLTextureType::Type2D,
                1,
                1,
                wgpu::hal::CopyExtent {
                    width,
                    height,
                    depth: 1,
                },
                None,
            );
            device.create_texture_from_hal::<wgpu::hal::api::Metal>(
                hal_texture,
                &wgpu::TextureDescriptor {
                    label: Some("gpui_wgpu_surface_buffer"),
                    size: wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: Self::FORMAT,
                    usage: Self::USAGE,
                    view_formats: &[],
                    texture_binding_view_dimension: None,
                },
                wgpu::wgt::TextureUses::UNINITIALIZED,
                true,
            )
        };
        Ok(Self {
            pixel_buffer,
            texture,
        })
    }

    /// The texture wgpu renders into.
    pub fn texture(&self) -> &wgpu::Texture {
        &self.texture
    }

    /// The pixel buffer to paint with `Window::paint_surface`.
    pub fn pixel_buffer(&self) -> CFRetained<CVPixelBuffer> {
        self.pixel_buffer.clone()
    }

    /// Whether a frame GPUI's Metal renderer drew with this buffer is still in flight.
    /// Rendering into the buffer then may tear that frame.
    pub fn is_in_use(&self) -> bool {
        self.surface_id().is_some_and(|id| {
            SAMPLED
                .lock()
                .map_or(true, |sampled| sampled.contains_key(&id))
        })
    }

    /// Counts this buffer in use, as a frame in flight that samples it does, until the
    /// returned guard drops.
    #[cfg(any(test, feature = "test-support"))]
    pub fn mark_in_use(&self) -> SampledSurfaces {
        SampledSurfaces::mark_ids(self.surface_id().into_iter().collect())
    }

    /// The buffer's system-wide IOSurface id, which `IOSurfaceLookup` resolves while
    /// anything keeps the surface alive.
    pub fn surface_id(&self) -> Option<u32> {
        CVPixelBufferGetIOSurface(Some(&self.pixel_buffer)).map(|surface| surface.id())
    }
}

fn new_bgra_pixel_buffer(width: usize, height: usize) -> Result<CFRetained<CVPixelBuffer>> {
    // SAFETY: The keys are immutable CoreVideo constants.
    let (surface_key, metal_key) = unsafe {
        (
            kCVPixelBufferIOSurfacePropertiesKey,
            kCVPixelBufferMetalCompatibilityKey,
        )
    };
    let surface_properties = CFDictionary::<CFType, CFType>::empty();
    let attributes = CFDictionary::<_, CFType>::from_slices(
        &[surface_key, metal_key],
        &[surface_properties.as_ref(), CFBoolean::new(true).as_ref()],
    );
    let mut pixel_buffer = ptr::null_mut();
    // SAFETY: The attributes map CFString keys to CF values and the output pointer is writable.
    let status = unsafe {
        CVPixelBufferCreate(
            None,
            width,
            height,
            kCVPixelFormatType_32BGRA,
            Some(attributes.as_opaque()),
            ptr::NonNull::from(&mut pixel_buffer),
        )
    };
    anyhow::ensure!(
        status == kCVReturnSuccess,
        "creating a BGRA pixel buffer: status {status}"
    );
    let pixel_buffer =
        ptr::NonNull::new(pixel_buffer).context("retrieving the BGRA pixel buffer")?;
    // SAFETY: The successful create call transfers ownership of this non-null buffer.
    Ok(unsafe { CFRetained::from_raw(pixel_buffer) })
}

/// The IOSurfaces a frame samples, each counted in use until the frame completes, so an app
/// that renders into a surface can see that a frame may still be reading it.
pub struct SampledSurfaces(Vec<u32>);

impl SampledSurfaces {
    pub(crate) fn mark(surfaces: &[gpui::PaintSurface]) -> Self {
        Self::mark_ids(
            surfaces
                .iter()
                .filter_map(|surface| CVPixelBufferGetIOSurface(Some(&surface.image_buffer)))
                .map(|surface| surface.id())
                .collect(),
        )
    }

    fn mark_ids(ids: Vec<u32>) -> Self {
        if let Ok(mut sampled) = SAMPLED.lock() {
            for id in &ids {
                *sampled.entry(*id).or_default() += 1;
            }
        }
        Self(ids)
    }
}

impl Drop for SampledSurfaces {
    fn drop(&mut self) {
        if let Ok(mut sampled) = SAMPLED.lock() {
            for id in &self.0 {
                if let Some(count) = sampled.get_mut(id) {
                    *count -= 1;
                    if *count == 0 {
                        sampled.remove(id);
                    }
                }
            }
        }
    }
}
