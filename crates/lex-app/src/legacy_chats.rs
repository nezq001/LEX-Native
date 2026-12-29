use std::{
    ffi::{c_char, c_int, c_void, CStr, CString},
    io,
    path::Path,
};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::{
    core::w,
    Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32},
};

#[derive(Default)]
pub(crate) struct Session {
    pub id: String,
    pub title: String,
    pub messages: Vec<(String, String, String)>,
}

struct Library(HMODULE);

impl Drop for Library {
    fn drop(&mut self) {
        unsafe {
            let _ = FreeLibrary(self.0);
        }
    }
}

type Callback =
    unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int;
type Open = unsafe extern "C" fn(*const c_char, *mut *mut c_void, c_int, *const c_char) -> c_int;
type Exec = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    Option<Callback>,
    *mut c_void,
    *mut *mut c_char,
) -> c_int;
type Close = unsafe extern "C" fn(*mut c_void) -> c_int;

pub(crate) fn read(path: &Path) -> io::Result<Vec<Session>> {
    let sql = c"PRAGMA trusted_schema=OFF;
            SELECT s.id,s.title,m.role,m.content,m.sources FROM sessions s
            LEFT JOIN messages m ON m.session=s.id ORDER BY s.updated,s.id,m.id LIMIT 20101";
    let mut sessions: Vec<Session> = Vec::new();
    read_only(path, sql, row, &mut sessions)?;
    Ok(sessions)
}

pub(crate) fn clipboard_entries(path: &Path) -> io::Result<Vec<String>> {
    let mut rows = Vec::new();
    read_only(path, c"PRAGMA trusted_schema=OFF; SELECT substr(text,1,4001) FROM clips ORDER BY time DESC, id DESC LIMIT 20;", clipboard_row, &mut rows)?;
    Ok(rows)
}

unsafe extern "C" fn clipboard_row(
    context: *mut c_void,
    count: c_int,
    values: *mut *mut c_char,
    _: *mut *mut c_char,
) -> c_int {
    if count != 1 || values.is_null() {
        return 1;
    }
    let value = unsafe { *values };
    if !value.is_null() {
        let text = unsafe { CStr::from_ptr(value) }.to_string_lossy();
        unsafe { &mut *context.cast::<Vec<String>>() }.push(text.into_owned());
    }
    0
}

pub(crate) fn document_roots(path: &Path) -> io::Result<Vec<std::path::PathBuf>> {
    let mut roots = Vec::new();
    read_only(
        path,
        c"PRAGMA trusted_schema=OFF; SELECT path FROM roots ORDER BY id LIMIT 10;",
        document_root_row,
        &mut roots,
    )?;
    Ok(roots)
}

unsafe extern "C" fn document_root_row(
    context: *mut c_void,
    count: c_int,
    values: *mut *mut c_char,
    _: *mut *mut c_char,
) -> c_int {
    if count != 1 || values.is_null() {
        return 1;
    }
    let value = unsafe { *values };
    if !value.is_null() {
        let text = unsafe { CStr::from_ptr(value) }.to_string_lossy();
        if text.chars().count() <= 32767 {
            unsafe { &mut *context.cast::<Vec<std::path::PathBuf>>() }.push(text.as_ref().into());
        }
    }
    0
}

fn read_only<T>(path: &Path, sql: &CStr, callback: Callback, rows: &mut T) -> io::Result<()> {
    let path = path
        .to_str()
        .ok_or_else(|| io::Error::other("Некорректный путь к архиву"))?;
    let path = CString::new(path).map_err(io::Error::other)?;
    let library = Library(
        unsafe { LoadLibraryExW(w!("winsqlite3.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
            .map_err(io::Error::other)?,
    );
    macro_rules! symbol {
        ($name:literal, $signature:ty) => {{
            let address = unsafe { GetProcAddress(library.0, windows::core::s!($name)) }
                .ok_or_else(|| io::Error::other("Системная SQLite недоступна"))?;
            unsafe {
                std::mem::transmute::<unsafe extern "system" fn() -> isize, $signature>(address)
            }
        }};
    }
    let open = symbol!("sqlite3_open_v2", Open);
    let exec = symbol!("sqlite3_exec", Exec);
    let close = symbol!("sqlite3_close", Close);
    let mut database = std::ptr::null_mut();
    let opened = unsafe { open(path.as_ptr(), &mut database, 1, std::ptr::null()) };
    let result = if opened == 0 {
        unsafe {
            exec(
                database,
                sql.as_ptr(),
                Some(callback),
                (rows as *mut T).cast(),
                std::ptr::null_mut(),
            )
        }
    } else {
        opened
    };
    if !database.is_null() {
        unsafe {
            close(database);
        }
    }
    if result != 0 {
        return Err(io::Error::other(format!(
            "Не удалось прочитать архив Python LEX (SQLite {result})."
        )));
    }
    Ok(())
}

unsafe extern "C" fn row(
    context: *mut c_void,
    count: c_int,
    values: *mut *mut c_char,
    _: *mut *mut c_char,
) -> c_int {
    if count != 5 {
        return 1;
    }
    let sessions = unsafe { &mut *context.cast::<Vec<Session>>() };
    let values = unsafe { std::slice::from_raw_parts(values, 5) };
    let text = |column: usize| {
        let ptr = values[column];
        if ptr.is_null() {
            return String::new();
        }
        let max_chars = if column == 4 { 32_000 } else { 12_000 };
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .chars()
            .take(max_chars)
            .collect()
    };
    let id = text(0);
    if id.is_empty() {
        return 1;
    }
    if sessions.last().is_none_or(|session| session.id != id) {
        if sessions.len() >= 100 {
            return 1;
        }
        sessions.push(Session {
            id,
            title: text(1),
            messages: Vec::new(),
        });
    }
    if !values[2].is_null() {
        let messages = &mut sessions
            .last_mut()
            .expect("row belongs to a session")
            .messages;
        if messages.len() >= 200 {
            return 1;
        }
        messages.push((text(2), text(3), text(4)));
    }
    0
}
