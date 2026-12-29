use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, VecDeque},
    fs::{self, File},
    io::{self, Read},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

const MAX_FILE: u64 = 5_000_000;
const MAX_TEXT: usize = 100_000;
const ROOT_LIMIT: usize = 10;
const FILE_LIMIT: usize = 200;
const CHUNK_LIMIT: usize = 1500;

#[derive(Clone, Default, Deserialize, Serialize)]
pub(crate) struct Library {
    roots: Vec<Root>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Root {
    path: PathBuf,
    indexed: bool,
    files: usize,
    skipped: usize,
    chunks: Vec<Source>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Source {
    pub path: PathBuf,
    pub part: usize,
    pub text: String,
    modified: u128,
    size: u64,
}

impl Source {
    pub fn label(&self) -> String {
        format!("{} · фрагмент {}", display_path(&self.path), self.part)
    }
}

impl Library {
    pub fn paths(&self) -> Vec<String> {
        self.roots
            .iter()
            .map(|root| display_path(&root.path))
            .collect()
    }

    pub fn add(&mut self, path: &Path) -> io::Result<usize> {
        if !path.is_absolute()
            || path.to_string_lossy().starts_with(r"\\")
            || is_link(&fs::symlink_metadata(path)?)
        {
            return Err(io::Error::other("Укажите обычную локальную папку."));
        }
        let path = path.canonicalize()?;
        if !path.is_dir() || !local_drive(&path) {
            return Err(io::Error::other("Укажите обычную локальную папку."));
        }
        if let Some(index) = self.roots.iter().position(|root| root.path == path) {
            return Ok(index);
        }
        if self.roots.len() >= ROOT_LIMIT {
            return Err(io::Error::other("Можно добавить до 10 папок."));
        }
        self.roots.push(Root {
            path,
            indexed: false,
            files: 0,
            skipped: 0,
            chunks: Vec::new(),
        });
        Ok(self.roots.len() - 1)
    }

    pub fn remove(&mut self, index: usize) -> io::Result<()> {
        if index >= self.roots.len() {
            return Err(io::Error::other("Выберите папку."));
        }
        self.roots.remove(index);
        Ok(())
    }

    pub fn index(&mut self, index: usize) -> io::Result<String> {
        let root = self
            .roots
            .get_mut(index)
            .ok_or_else(|| io::Error::other("Выберите папку."))?;
        let base = &root.path;
        if base.canonicalize()? != *base || is_link(&fs::symlink_metadata(base)?) {
            return Err(io::Error::other("Выбранная папка изменилась."));
        }
        let mut queue = VecDeque::from([base.clone()]);
        let mut visited = 0;
        let mut files = 0;
        let mut skipped = 0;
        let mut chunks = Vec::new();
        while let Some(dir) = queue.pop_front() {
            visited += 1;
            if visited > 1000 || files + skipped >= FILE_LIMIT || chunks.len() >= CHUNK_LIMIT {
                break;
            }
            let mut entries = match fs::read_dir(&dir) {
                Ok(entries) => entries
                    .filter_map(Result::ok)
                    .take(4000)
                    .collect::<Vec<_>>(),
                Err(error) if dir == *base => return Err(error),
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            };
            entries.sort_unstable_by_key(|entry| entry.file_name());
            for entry in entries {
                if files + skipped >= FILE_LIMIT || chunks.len() >= CHUNK_LIMIT {
                    break;
                }
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                let path = entry.path();
                if kind.is_dir() {
                    if queue.len() < 1000
                        && !entry.file_name().to_string_lossy().starts_with('.')
                        && fs::symlink_metadata(&path).is_ok_and(|meta| !is_link(&meta))
                    {
                        queue.push_back(path);
                    }
                } else if format(&path).is_some() {
                    match read_document(base, &path) {
                        Ok((text, modified, size)) => {
                            let letters = text.chars().take(MAX_TEXT).collect::<Vec<_>>();
                            let mut added = false;
                            for (part, start) in (0..letters.len()).step_by(850).enumerate() {
                                if chunks.len() >= CHUNK_LIMIT {
                                    break;
                                }
                                let snippet: String = letters
                                    [start..(start + 1000).min(letters.len())]
                                    .iter()
                                    .collect();
                                if !snippet.trim().is_empty() {
                                    added = true;
                                    chunks.push(Source {
                                        path: path.clone(),
                                        part: part + 1,
                                        text: snippet,
                                        modified,
                                        size,
                                    });
                                }
                            }
                            if added {
                                files += 1;
                            } else {
                                skipped += 1;
                            }
                        }
                        Err(_) => skipped += 1,
                    }
                }
            }
        }
        root.indexed = true;
        root.files = files;
        root.skipped = skipped;
        root.chunks = chunks;
        Ok(format!(
            "Файлов: {files}, фрагментов: {}, пропущено: {skipped}.",
            root.chunks.len()
        ))
    }

    pub fn search(&self, query: &str) -> Vec<Source> {
        let normalized = normalize(query);
        let terms = tokens(&normalized)
            .filter(|t| {
                !matches!(
                    *t,
                    "что"
                        | "как"
                        | "это"
                        | "для"
                        | "или"
                        | "где"
                        | "есть"
                        | "когда"
                        | "мне"
                        | "какие"
                        | "какой"
                        | "какая"
                        | "сколько"
                )
            })
            .map(stem)
            .take(24)
            .collect::<BTreeSet<_>>();
        if terms.is_empty() {
            return Vec::new();
        }
        let mut matches = Vec::new();
        for root in &self.roots {
            for chunk in &root.chunks {
                let mut matched = BTreeSet::new();
                let mut occurrences = 0;
                let normalized = normalize(&chunk.text);
                for word in tokens(&normalized) {
                    if let Some(term) = terms.get(&stem(word)) {
                        matched.insert(term);
                        occurrences += 1;
                    }
                }
                if !matched.is_empty() {
                    let score = matched.len() * 16 + occurrences.min(12);
                    matches.push((score, root, chunk));
                }
            }
        }
        matches.sort_by_key(|(score, _, _)| std::cmp::Reverse(*score));
        let mut hits = Vec::<Source>::new();
        for (_, root, source) in matches.into_iter().take(80) {
            if hits.len() == 6 {
                break;
            }
            if !valid_source(root, source) {
                continue;
            }
            if hits
                .iter()
                .any(|prior| prior.path == source.path && prior.part.abs_diff(source.part) <= 1)
            {
                continue;
            }
            hits.push(source.clone());
        }
        hits
    }

    pub fn validate(&self, source: &Source) -> bool {
        self.roots.iter().any(|root| valid_source(root, source))
    }
}

fn normalize(text: &str) -> String {
    text.to_lowercase().replace('ё', "е")
}

fn tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|token| token.chars().count() >= 3)
}
fn stem(word: &str) -> String {
    word.chars().take(6).collect()
}

fn format(path: &Path) -> Option<String> {
    let format = path.extension()?.to_str()?.to_ascii_lowercase();
    matches!(format.as_str(), "txt" | "md" | "docx" | "pdf").then_some(format)
}

fn local_drive(path: &Path) -> bool {
    let path = path.to_string_lossy();
    let plain = path.strip_prefix(r"\\?\").unwrap_or(&path);
    let Some(root) = plain
        .get(..3)
        .filter(|p| p.as_bytes()[1] == b':' && p.ends_with('\\'))
    else {
        return false;
    };
    let root: Vec<_> = root.encode_utf16().chain([0]).collect();
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDriveTypeW(root: *const u16) -> u32;
    }
    matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3 | 5)
}

fn is_link(meta: &fs::Metadata) -> bool {
    meta.file_attributes() & 0x400 != 0
}

fn stamp(path: &Path) -> io::Result<(u128, u64)> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || is_link(&meta) || meta.len() > MAX_FILE {
        return Err(io::Error::other("Файл недоступен или превышает 5 МБ."));
    }
    let modified = meta
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    Ok((modified, meta.len()))
}

fn valid_source(root: &Root, source: &Source) -> bool {
    source.path.starts_with(&root.path)
        && source
            .path
            .canonicalize()
            .is_ok_and(|actual| actual == source.path)
        && stamp(&source.path).is_ok_and(|value| value == (source.modified, source.size))
}

fn read_document(base: &Path, path: &Path) -> io::Result<(String, u128, u64)> {
    let before = stamp(path)?;
    if !path.starts_with(base) || path.canonicalize()? != path {
        return Err(io::Error::other("Файл вне папки."));
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_FILE + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE {
        return Err(io::Error::other("Файл превышает 5 МБ."));
    }
    let text = match format(path).as_deref() {
        Some("docx") => docx(&bytes)?,
        Some("pdf") => pdf_extract::extract_text_from_mem(&bytes).map_err(io::Error::other)?,
        _ => plain(&bytes)?,
    };
    if stamp(path)? != before {
        return Err(io::Error::other("Файл изменился."));
    }
    Ok((text.replace('\0', ""), before.0, before.1))
}

fn plain(bytes: &[u8]) -> io::Result<String> {
    if let Some(body) = bytes
        .strip_prefix(&[0xff, 0xfe])
        .or_else(|| bytes.strip_prefix(&[0xfe, 0xff]))
    {
        let decode = if bytes[0] == 0xff {
            u16::from_le_bytes
        } else {
            u16::from_be_bytes
        };
        let letters = body
            .chunks_exact(2)
            .map(|pair| decode([pair[0], pair[1]]))
            .collect::<Vec<_>>();
        return Ok(String::from_utf16_lossy(&letters));
    }
    if bytes.iter().take(1024).any(|&b| b == 0) {
        return Err(io::Error::other("Двоичный файл."));
    }
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Ok(text.into());
    }
    const HIGH: &str = "ЂЃ‚ѓ„…†‡€‰Љ‹ЊЌЋЏђ‘’“”•–—�™љ›њќћџ\u{A0}ЎўЈ¤Ґ¦§Ё©Є«¬\u{AD}®Ї°±Ііґµ¶·ё№є»јЅѕї";
    let table = HIGH.chars().collect::<Vec<_>>();
    Ok(bytes
        .iter()
        .map(|&byte| match byte {
            0..=127 => char::from(byte),
            128..=191 => table[usize::from(byte) - 128],
            _ => char::from_u32(1040 + u32::from(byte - 192)).unwrap_or('�'),
        })
        .collect())
}

fn docx(bytes: &[u8]) -> io::Result<String> {
    let mut zip = zip::ZipArchive::new(io::Cursor::new(bytes)).map_err(io::Error::other)?;
    let xml = zip.by_name("word/document.xml").map_err(io::Error::other)?;
    let mut text = String::new();
    xml.take(2_000_001).read_to_string(&mut text)?;
    if text.len() > 2_000_000 {
        return Err(io::Error::other("Слишком большой XML."));
    }
    let tree = roxmltree::Document::parse(&text).map_err(io::Error::other)?;
    let mut output = String::new();
    for paragraph in tree.descendants().filter(|node| node.has_tag_name("p")) {
        for run in paragraph
            .descendants()
            .filter(|node| node.has_tag_name("t"))
        {
            if let Some(text) = run.text() {
                output.push_str(text);
            }
        }
        output.push('\n');
    }
    Ok(output)
}

fn display_path(path: &Path) -> String {
    let value = path.to_string_lossy();
    value.strip_prefix(r"\\?\").unwrap_or(&value).to_owned()
}

pub(crate) fn original_path(path: &Path) -> PathBuf {
    PathBuf::from(display_path(path))
}
