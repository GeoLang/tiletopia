use std::ffi::CStr;

use image::RgbImage;
use turbojpeg_sys as ffi;

use crate::CaptureError;

// libjpeg keeps every coefficient of a progressive jpeg in memory until its last scan
const MOST_PROGRESSIVE_PIXELS: u64 = 8192 * 8192;
const MOST_SCANS: i32 = 500;

struct Decompressor {
    handle: ffi::tjhandle,
}

impl Drop for Decompressor {
    fn drop(&mut self) {
        // SAFETY: the handle came from tj3Init and is destroyed once
        unsafe { ffi::tj3Destroy(self.handle) }
    }
}

impl Decompressor {
    fn last_error(&self) -> String {
        // SAFETY: tj3GetErrorStr returns a nul-terminated string that lasts until the next call
        unsafe { CStr::from_ptr(ffi::tj3GetErrorStr(self.handle)) }
            .to_string_lossy()
            .into_owned()
    }

    fn check(&self, status: i32) -> Result<(), String> {
        // SAFETY: the handle is live
        let is_warning = || {
            let code = unsafe { ffi::tj3GetErrorCode(self.handle) };
            code == ffi::TJERR_TJERR_WARNING as i32
        };
        if status == 0 || is_warning() {
            return Ok(());
        }
        Err(self.last_error())
    }

    fn parameter(&self, parameter: ffi::TJPARAM) -> i32 {
        // SAFETY: the handle is live
        unsafe { ffi::tj3Get(self.handle, parameter as i32) }
    }
}

pub enum JpegFailure {
    Undecodable(String),
    Job(CaptureError),
}

impl From<CaptureError> for JpegFailure {
    fn from(error: CaptureError) -> Self {
        Self::Job(error)
    }
}

pub fn for_each_band(
    jpeg: &[u8],
    band_rows: u32,
    mut on_band: impl FnMut(RgbImage) -> Result<(), CaptureError>,
) -> Result<(), JpegFailure> {
    // SAFETY: tj3Init takes a valid TJINIT value
    let handle = unsafe { ffi::tj3Init(ffi::TJINIT_TJINIT_DECOMPRESS as i32) };
    if handle.is_null() {
        return Err(JpegFailure::Undecodable("tj3Init failed".to_string()));
    }
    let decompressor = Decompressor { handle };
    // SAFETY: the slice outlives the call, and its length is passed with it
    let status =
        unsafe { ffi::tj3DecompressHeader(handle, jpeg.as_ptr(), jpeg.len() as ffi::size_t) };
    decompressor
        .check(status)
        .map_err(JpegFailure::Undecodable)?;

    let width = decompressor.parameter(ffi::TJPARAM_TJPARAM_JPEGWIDTH) as u32;
    let height = decompressor.parameter(ffi::TJPARAM_TJPARAM_JPEGHEIGHT) as u32;
    let is_progressive = decompressor.parameter(ffi::TJPARAM_TJPARAM_PROGRESSIVE) == 1;
    if is_progressive && u64::from(width) * u64::from(height) > MOST_PROGRESSIVE_PIXELS {
        return Err(JpegFailure::Job(CaptureError::Input(format!(
            "it is a progressive JPEG of {width}x{height} pixels, and one over 8192x8192 has to be saved as a baseline JPEG"
        ))));
    }
    // tj3Decompress8 ignores the cropping region of a lossless jpeg and writes every row
    if decompressor.parameter(ffi::TJPARAM_TJPARAM_LOSSLESS) == 1 {
        return Err(JpegFailure::Undecodable(
            "it is a lossless JPEG".to_string(),
        ));
    }
    // SAFETY: the handle is live
    unsafe { ffi::tj3Set(handle, ffi::TJPARAM_TJPARAM_SCANLIMIT as i32, MOST_SCANS) };

    let mut row = 0;
    while row < height {
        let rows = band_rows.min(height - row);
        let region = ffi::tjregion {
            x: 0,
            y: row as i32,
            w: width as i32,
            h: rows as i32,
        };
        let mut band = RgbImage::new(width, rows);
        // SAFETY: the band has rows * width * 3 bytes, which is what the cropping region decodes to at pitch 0
        let status = unsafe {
            let cropped = ffi::tj3SetCroppingRegion(handle, region);
            if cropped == 0 {
                ffi::tj3Decompress8(
                    handle,
                    jpeg.as_ptr(),
                    jpeg.len() as ffi::size_t,
                    band.as_mut_ptr(),
                    0,
                    ffi::TJPF_TJPF_RGB,
                )
            } else {
                cropped
            }
        };
        decompressor
            .check(status)
            .map_err(JpegFailure::Undecodable)?;
        on_band(band)?;
        row += rows;
    }
    Ok(())
}

pub fn encode(image: &RgbImage, quality: i32, subsampling: turbojpeg::Subsamp) -> Vec<u8> {
    turbojpeg::compress(
        turbojpeg::Image {
            pixels: image.as_raw().as_slice(),
            width: image.width() as usize,
            pitch: image.width() as usize * 3,
            height: image.height() as usize,
            format: turbojpeg::PixelFormat::RGB,
        },
        quality,
        subsampling,
    )
    .expect("an RGB image within the JPEG size limit compresses")
    .to_vec()
}

pub fn decode(jpeg: &[u8]) -> RgbImage {
    let image = turbojpeg::decompress(jpeg, turbojpeg::PixelFormat::RGB)
        .expect("a JPEG this crate wrote decodes");
    RgbImage::from_raw(image.width as u32, image.height as u32, image.pixels)
        .expect("a tightly packed RGB image")
}
