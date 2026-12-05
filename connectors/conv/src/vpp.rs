//! Scaling and copying pictures on the GPU (VA-API video processing), straight through libva:
//! the codec library has no wrapper for it.

use std::rc::Rc;

use libva::Display;
use libva::bindings as va;

/// `VAProcPipelineParameterBuffer` (va_vpp.h, libva 2.x). Its size and offsets were checked
/// against the C header (224 bytes on x86-64); a test keeps the size.
#[repr(C)]
struct ProcPipeline {
    surface: u32,
    surface_region: *const va::VARectangle,
    surface_color_standard: u32,
    output_region: *const va::VARectangle,
    output_background_color: u32,
    output_color_standard: u32,
    pipeline_flags: u32,
    filter_flags: u32,
    filters: *mut u32,
    num_filters: u32,
    forward_references: *mut u32,
    num_forward_references: u32,
    backward_references: *mut u32,
    num_backward_references: u32,
    rotation_state: u32,
    blend_state: *const u8,
    mirror_state: u32,
    additional_outputs: *mut u32,
    num_additional_outputs: u32,
    input_surface_flag: u32,
    output_surface_flag: u32,
    input_color_properties: [u8; 8],
    output_color_properties: [u8; 8],
    processing_mode: u32,
    output_hdr_metadata: *const u8,
    va_reserved: [u32; 16],
}

pub struct Vpp {
    display: Rc<Display>,
    config: u32,
    context: u32,
}

fn check(status: i32, what: &str) -> anyhow::Result<()> {
    anyhow::ensure!(status == 0, "{what}: VA status {status}");
    Ok(())
}

impl Vpp {
    /// `width` x `height`: the size of the pictures drawn into. Mesa (AMD) refuses a context of size 0, Intel's driver does not care.
    pub fn new(display: &Rc<Display>, width: u32, height: u32) -> anyhow::Result<Self> {
        let dpy = display.handle();
        let (mut config, mut context) = (0u32, 0u32);
        // SAFETY: a valid display; out-pointers to locals.
        unsafe {
            check(va::vaCreateConfig(dpy, va::VAProfile::VAProfileNone, va::VAEntrypoint::VAEntrypointVideoProc, std::ptr::null_mut(), 0, &mut config), "video processing config")?;
            if let Err(e) = check(va::vaCreateContext(dpy, config, width as i32, height as i32, va::constants::VA_PROGRESSIVE as i32, std::ptr::null_mut(), 0, &mut context), "video processing context") {
                va::vaDestroyConfig(dpy, config);
                return Err(e);
            }
        }
        Ok(Self { display: display.clone(), config, context })
    }

    /// Draws the `sw`x`sh` picture in `src` into the top left `dw`x`dh` of `dst`, scaled.
    pub fn run(&self, src: u32, sw: u32, sh: u32, dst: u32, dw: u32, dh: u32) -> anyhow::Result<()> {
        let dpy = self.display.handle();
        let from = va::VARectangle { x: 0, y: 0, width: sw as u16, height: sh as u16 };
        let to = va::VARectangle { x: 0, y: 0, width: dw as u16, height: dh as u16 };
        // SAFETY: all-zero is a valid value of this plain C struct (null pointers, no flags).
        let mut p: ProcPipeline = unsafe { std::mem::zeroed() };
        p.surface = src;
        p.surface_region = &from;
        p.output_region = &to;
        p.output_background_color = 0xff00_0000;
        p.filter_flags = va::constants::VA_FILTER_SCALING_HQ;
        let mut buf = 0u32;
        // SAFETY: the parameter buffer is copied by vaCreateBuffer; the rectangles it points to
        // live until vaEndPicture returns.
        unsafe {
            check(
                va::vaCreateBuffer(dpy, self.context, va::VABufferType::VAProcPipelineParameterBufferType, std::mem::size_of::<ProcPipeline>() as u32, 1, &mut p as *mut _ as *mut _, &mut buf),
                "video processing buffer",
            )?;
            let r = (|| {
                check(va::vaBeginPicture(dpy, self.context, dst), "video processing begin")?;
                check(va::vaRenderPicture(dpy, self.context, &mut buf, 1), "video processing render")?;
                check(va::vaEndPicture(dpy, self.context), "video processing end")
            })();
            va::vaDestroyBuffer(dpy, buf);
            r
        }
    }
}

impl Drop for Vpp {
    fn drop(&mut self) {
        // SAFETY: created in new() on this display.
        unsafe {
            va::vaDestroyContext(self.display.handle(), self.context);
            va::vaDestroyConfig(self.display.handle(), self.config);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn layout_matches_libva() {
        assert_eq!(std::mem::size_of::<super::ProcPipeline>(), 224);
        assert_eq!(std::mem::offset_of!(super::ProcPipeline, input_color_properties), 132);
        assert_eq!(std::mem::offset_of!(super::ProcPipeline, output_hdr_metadata), 152);
        assert_eq!(std::mem::offset_of!(super::ProcPipeline, va_reserved), 160);
    }
}
