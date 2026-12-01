use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows::Win32::Foundation::{COLORREF, GENERIC_READ};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::{PCWSTR, Result};

use crate::state::{Background, Theme};

pub struct Palette {
    pub base: COLORREF,
    pub strip: COLORREF,
    pub toolbar: COLORREF,
    pub field: COLORREF,
    pub hover: COLORREF,
    pub border: COLORREF,
    pub accent: COLORREF,
}

pub const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16)
}

const fn palette(colors: [u32; 7]) -> Palette {
    const fn color(hex: u32) -> COLORREF {
        rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
    }
    Palette {
        base: color(colors[0]),
        strip: color(colors[1]),
        toolbar: color(colors[2]),
        field: color(colors[3]),
        hover: color(colors[4]),
        border: color(colors[5]),
        accent: color(colors[6]),
    }
}

pub static STILL: Palette = palette([
    0x0f131b, 0x131822, 0x181e2a, 0x202837, 0x2b3548, 0x313c50, 0x97d6c7,
]);
static SLATE: Palette = palette([
    0x0e1725, 0x142034, 0x192840, 0x233553, 0x30466a, 0x40587b, 0xa4ccff,
]);
static FOREST: Palette = palette([
    0x111a17, 0x18251e, 0x1d2e25, 0x273c31, 0x355044, 0x456457, 0xb2dfa9,
]);
static PLUM: Palette = palette([
    0x1c1526, 0x271d34, 0x30243f, 0x3e3050, 0x503f65, 0x614e78, 0xe3baff,
]);

pub fn theme_palette(theme: Theme) -> &'static Palette {
    match theme {
        Theme::Still => &STILL,
        Theme::Slate => &SLATE,
        Theme::Forest => &FOREST,
        Theme::Plum => &PLUM,
    }
}

impl Palette {
    pub fn backdrop(&self, background: Background) -> COLORREF {
        if let Background::Solid(value) = background {
            COLORREF(value & 0x00ff_ffff)
        } else {
            self.base
        }
    }
}

const IMAGE_FILE: &str = "home-image.bin";
const IMAGE_MAGIC: [u8; 4] = *b"SHI1";
const MAX_WIDTH: u32 = 960;
const MAX_HEIGHT: u32 = 540;

pub struct Wallpaper {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl Wallpaper {
    pub fn import(path: &Path) -> Result<Self> {
        let invalid =
            || windows::core::Error::from_hresult(windows::Win32::Foundation::E_INVALIDARG);
        if !fs::metadata(path).is_ok_and(|info| info.is_file() && info.len() <= 24 * 1024 * 1024) {
            return Err(invalid());
        }
        let filename: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        unsafe {
            let factory: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let decoder = factory.CreateDecoderFromFilename(
                PCWSTR(filename.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )?;
            if ![
                GUID_ContainerFormatPng,
                GUID_ContainerFormatJpeg,
                GUID_ContainerFormatBmp,
            ]
            .contains(&decoder.GetContainerFormat()?)
            {
                return Err(invalid());
            }
            let frame = decoder.GetFrame(0)?;
            let (mut width, mut height) = (0, 0);
            frame.GetSize(&mut width, &mut height)?;
            if width == 0 || height == 0 || u64::from(width) * u64::from(height) > 24_000_000 {
                return Err(invalid());
            }
            let (width, height) = fit_image(width, height);
            let scaled = factory.CreateBitmapScaler()?;
            scaled.Initialize(&frame, width, height, WICBitmapInterpolationModeFant)?;
            let format = factory.CreateFormatConverter()?;
            format.Initialize(
                &scaled,
                &GUID_WICPixelFormat24bppBGR,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )?;
            let stride = stride(width);
            let mut pixels = vec![0; stride as usize * height as usize];
            format.CopyPixels(std::ptr::null(), stride, &mut pixels)?;
            // Shade at import so home text stays legible without another paint buffer.
            for byte in &mut pixels {
                *byte = 7 + (u16::from(*byte) * 46 / 100) as u8;
            }
            Ok(Self {
                width,
                height,
                pixels,
            })
        }
    }

    pub fn read(directory: &Path) -> io::Result<Self> {
        let mut file = File::open(directory.join(IMAGE_FILE))?;
        let mut header = [0; 12];
        file.read_exact(&mut header)?;
        let width = u32::from_le_bytes(header[4..8].try_into().unwrap());
        let height = u32::from_le_bytes(header[8..].try_into().unwrap());
        if header[..4] != IMAGE_MAGIC
            || !(1..=MAX_WIDTH).contains(&width)
            || !(1..=MAX_HEIGHT).contains(&height)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid home image",
            ));
        }
        let mut pixels = vec![0; stride(width) as usize * height as usize];
        file.read_exact(&mut pixels)?;
        Ok(Self {
            width,
            height,
            pixels,
        })
    }

    pub fn write(&self, directory: &Path) -> io::Result<()> {
        let temporary = directory.join("home-image.tmp");
        let mut file = File::create(&temporary)?;
        file.write_all(&IMAGE_MAGIC)?;
        file.write_all(&self.width.to_le_bytes())?;
        file.write_all(&self.height.to_le_bytes())?;
        file.write_all(&self.pixels)?;
        file.sync_all()?;
        drop(file);
        fs::rename(temporary, directory.join(IMAGE_FILE))
    }
}

fn stride(width: u32) -> u32 {
    (width * 3).next_multiple_of(4)
}

fn fit_image(width: u32, height: u32) -> (u32, u32) {
    if width <= MAX_WIDTH && height <= MAX_HEIGHT {
        (width, height)
    } else if u64::from(width) * u64::from(MAX_HEIGHT) >= u64::from(height) * u64::from(MAX_WIDTH) {
        (
            MAX_WIDTH,
            (u64::from(height) * u64::from(MAX_WIDTH) / u64::from(width)).max(1) as u32,
        )
    } else {
        (
            (u64::from(width) * u64::from(MAX_HEIGHT) / u64::from(height)).max(1) as u32,
            MAX_HEIGHT,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wallpaper_dimensions_stay_in_budget() {
        assert_eq!(fit_image(3840, 2160), (960, 540));
        assert_eq!(fit_image(1000, 2000), (270, 540));
        assert_eq!(fit_image(400, 300), (400, 300));
        assert_eq!(stride(1), 4);
    }
}
