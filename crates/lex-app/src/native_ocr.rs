use std::os::windows::ffi::OsStrExt;
use std::{
    ffi::{c_char, c_int, c_void, CStr, CString},
    io,
    path::Path,
};
use windows::{
    core::{s, PCWSTR},
    Win32::{
        Foundation::{FreeLibrary, HANDLE, HMODULE},
        Storage::FileSystem::GetShortPathNameW,
        System::LibraryLoader::{
            GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
        },
    },
};

use crate::screen_capture::Frame;

struct Library(HMODULE);
impl Drop for Library {
    fn drop(&mut self) {
        unsafe {
            let _ = FreeLibrary(self.0);
        }
    }
}

struct Recognizer {
    handle: *mut c_void,
    delete: unsafe extern "C" fn(*mut c_void),
}
impl Drop for Recognizer {
    fn drop(&mut self) {
        unsafe {
            (self.delete)(self.handle);
        }
    }
}

pub fn read(runtime: &Path, data: &Path, frame: &Frame) -> io::Result<String> {
    Ok(recognize_lines(runtime, data, frame, false)?
        .into_iter()
        .map(|line| line.text)
        .collect::<Vec<_>>()
        .join("\n")
        .chars()
        .take(3500)
        .collect())
}

pub(crate) struct Line {
    pub text: String,
    pub bounds: Option<[i32; 4]>,
}

pub(crate) fn positioned_lines(
    runtime: &Path,
    data: &Path,
    frame: &Frame,
) -> io::Result<Vec<Line>> {
    recognize_lines(runtime, data, frame, true)
}

fn recognize_lines(
    runtime: &Path,
    data: &Path,
    frame: &Frame,
    positioned: bool,
) -> io::Result<Vec<Line>> {
    let path = std::fs::read_dir(runtime)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name().is_some_and(|name| {
                let name = name.to_string_lossy();
                name.starts_with("tesseract55-") && name.ends_with(".dll")
            })
        })
        .ok_or_else(|| io::Error::other("Библиотека Tesseract отсутствует."))?;
    let path = std::path::absolute(path)?;
    let file: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let data = narrow_path(data)?;
    let gray: Vec<u8> = frame
        .rgb
        .chunks_exact(3)
        .map(|p| ((77 * u32::from(p[0]) + 150 * u32::from(p[1]) + 29 * u32::from(p[2])) >> 8) as u8)
        .collect();
    // Load only the bundled native library and its dependencies.
    let library = Library(
        unsafe {
            LoadLibraryExW(
                PCWSTR(file.as_ptr()),
                HANDLE::default(),
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            )
        }
        .map_err(io::Error::other)?,
    );
    macro_rules! entry {
        ($name:literal, $ty:ty) => {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(
                GetProcAddress(library.0, s!($name)).ok_or_else(io::Error::last_os_error)?,
            )
        };
    }
    // Tesseract owns returned text, borrows the image during recognition and uses the C ABI.
    unsafe {
        let create = entry!("TessBaseAPICreate", unsafe extern "C" fn() -> *mut c_void);
        let delete = entry!("TessBaseAPIDelete", unsafe extern "C" fn(*mut c_void));
        let init = entry!(
            "TessBaseAPIInit2",
            unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char, c_int) -> c_int
        );
        let mode = entry!(
            "TessBaseAPISetPageSegMode",
            unsafe extern "C" fn(*mut c_void, c_int)
        );
        let set = entry!(
            "TessBaseAPISetImage",
            unsafe extern "C" fn(*mut c_void, *const u8, c_int, c_int, c_int, c_int)
        );
        let dpi = entry!(
            "TessBaseAPISetSourceResolution",
            unsafe extern "C" fn(*mut c_void, c_int)
        );
        let recognize = entry!(
            "TessBaseAPIRecognize",
            unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int
        );
        let get_iterator = entry!(
            "TessBaseAPIGetIterator",
            unsafe extern "C" fn(*mut c_void) -> *mut c_void
        );
        let text = entry!(
            "TessResultIteratorGetUTF8Text",
            unsafe extern "C" fn(*mut c_void, c_int) -> *mut c_char
        );
        let next = entry!(
            "TessResultIteratorNext",
            unsafe extern "C" fn(*mut c_void, c_int) -> c_int
        );
        let confidence = entry!(
            "TessResultIteratorConfidence",
            unsafe extern "C" fn(*const c_void, c_int) -> f32
        );
        let drop_iterator = entry!(
            "TessResultIteratorDelete",
            unsafe extern "C" fn(*mut c_void)
        );
        let release = entry!("TessDeleteText", unsafe extern "C" fn(*mut c_char));
        let handle = create();
        if handle.is_null() {
            return Err(io::Error::other("Не удалось создать Tesseract."));
        }
        let api = Recognizer { handle, delete };
        if init(api.handle, data.as_ptr(), c"rus+eng".as_ptr(), 1) != 0 {
            return Err(io::Error::other(
                "Не удалось загрузить русский и английский словари OCR.",
            ));
        }
        mode(api.handle, 11); // Sparse text works for both app windows and separated HUD labels.
        let mean = gray.iter().step_by(19).map(|&p| u64::from(p)).sum::<u64>()
            / gray.len().div_ceil(19) as u64;
        let gray: Vec<u8> = if mean < 95 {
            gray.into_iter().map(|p| 255 - p).collect()
        } else {
            gray
        };
        set(
            api.handle,
            gray.as_ptr(),
            frame.width as i32,
            frame.height as i32,
            1,
            frame.width as i32,
        );
        dpi(api.handle, 144);
        if recognize(api.handle, std::ptr::null_mut()) != 0 {
            return Err(io::Error::other("Tesseract не вернул результат."));
        }
        let iterator = get_iterator(api.handle);
        if iterator.is_null() {
            return Ok(Vec::new());
        }
        let iterator = Recognizer {
            handle: iterator,
            delete: drop_iterator,
        };
        const TEXT_LINE: c_int = 2;
        let geometry = if positioned {
            let page = entry!(
                "TessResultIteratorGetPageIteratorConst",
                unsafe extern "C" fn(*const c_void) -> *const c_void
            )(iterator.handle);
            let bounding_box = entry!(
                "TessPageIteratorBoundingBox",
                unsafe extern "C" fn(
                    *const c_void,
                    c_int,
                    *mut c_int,
                    *mut c_int,
                    *mut c_int,
                    *mut c_int,
                ) -> c_int
            );
            if page.is_null() {
                return Ok(Vec::new());
            }
            Some((page, bounding_box))
        } else {
            None
        };
        let (min_confidence, min_chars) = if positioned { (70.0, 1) } else { (62.0, 3) };
        let mut lines = Vec::new();
        for _ in 0..120 {
            if confidence(iterator.handle, TEXT_LINE) >= min_confidence {
                let ptr = text(iterator.handle, TEXT_LINE);
                if !ptr.is_null() {
                    let value: String = CStr::from_ptr(ptr)
                        .to_string_lossy()
                        .trim()
                        .chars()
                        .take(250)
                        .collect();
                    release(ptr);
                    if value.chars().filter(|c| c.is_alphanumeric()).count() >= min_chars {
                        let bounds = geometry.and_then(|(page, bounds)| {
                            let (mut left, mut top, mut right, mut bottom) = (0, 0, 0, 0);
                            (bounds(
                                page,
                                TEXT_LINE,
                                &mut left,
                                &mut top,
                                &mut right,
                                &mut bottom,
                            ) != 0)
                                .then_some([left, top, right, bottom])
                        });
                        lines.push(Line {
                            text: value,
                            bounds,
                        });
                    }
                }
            }
            if next(iterator.handle, TEXT_LINE) == 0 {
                break;
            }
        }
        Ok(lines)
    }
}

fn narrow_path(path: &Path) -> io::Result<CString> {
    let path = std::path::absolute(path)?;
    if let Some(value) = path.to_str().filter(|path| path.is_ascii()) {
        return CString::new(value).map_err(io::Error::other);
    }
    let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut short = vec![0; 32768];
    let len = unsafe { GetShortPathNameW(PCWSTR(wide.as_ptr()), Some(&mut short)) } as usize;
    if len == 0 || len >= short.len() {
        return Err(io::Error::other(
            "Не удалось открыть папку языковых данных OCR.",
        ));
    }
    CString::new(String::from_utf16_lossy(&short[..len])).map_err(io::Error::other)
}
