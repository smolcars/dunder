use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use http_body_util::Full;
use hyper::body::Bytes;
use hyper::header::{
    ALLOW, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HeaderName,
    HeaderValue, LOCATION, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use hyper::{Method, Response, StatusCode};

use crate::admin;
use crate::http::error_response;

/// Maximum number of files loaded from `dashboard.dir`.
pub const MAX_FILES: usize = 256;

/// Maximum combined byte size of all files loaded from `dashboard.dir` (16 MiB).
pub const MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;

/// Maximum path nesting depth under `dashboard.dir` (counted in path segments, e.g.
/// `index.html` is depth 1, `assets/app.js` is depth 2).
pub const MAX_DEPTH: usize = 8;

/// Strict Content-Security-Policy attached to every dashboard response.
pub const DASHBOARD_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; font-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

pub const CACHE_CONTROL_NO_CACHE: &str = "no-cache";
pub const CACHE_CONTROL_IMMUTABLE: &str = "public, max-age=31536000, immutable";

const CROSS_ORIGIN_OPENER_POLICY: HeaderName =
    HeaderName::from_static("cross-origin-opener-policy");
const DASHBOARD_PREFIX: &str = "/admin/";
const DASHBOARD_ROOT: &str = "/admin";

#[derive(Debug)]
pub enum DashboardError {
    RootNotDirectory {
        path: PathBuf,
    },
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    SymlinkNotAllowed {
        path: PathBuf,
    },
    RootEndsInParentDir {
        path: PathBuf,
    },
    UnsupportedFileType {
        path: PathBuf,
    },
    InvalidPathSegment {
        path: PathBuf,
        segment: String,
    },
    DepthLimitExceeded {
        path: PathBuf,
        max_depth: usize,
    },
    FileCountLimitExceeded {
        path: PathBuf,
        max_files: usize,
    },
    TotalSizeLimitExceeded {
        path: PathBuf,
        max_bytes: usize,
    },
    UnsupportedExtension {
        path: PathBuf,
    },
    ChangedWhileLoading {
        path: PathBuf,
    },
    MissingIndexHtml {
        root: PathBuf,
    },
}

impl fmt::Display for DashboardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RootNotDirectory { path } => {
                write!(
                    f,
                    "dashboard directory {} is not a directory",
                    path.display()
                )
            }
            Self::Io { path, source } => {
                write!(
                    f,
                    "failed to read dashboard path {}: {source}",
                    path.display()
                )
            }
            Self::SymlinkNotAllowed { path } => {
                write!(
                    f,
                    "dashboard path {} is a symbolic link, which is not allowed",
                    path.display()
                )
            }
            Self::UnsupportedFileType { path } => {
                write!(
                    f,
                    "dashboard path {} is neither a regular file nor a directory",
                    path.display()
                )
            }
            Self::RootEndsInParentDir { path } => {
                write!(
                    f,
                    "dashboard directory {} must name the directory itself, not end in `..`",
                    path.display()
                )
            }
            Self::InvalidPathSegment { path, segment } => {
                write!(
                    f,
                    "dashboard path {} has invalid name {segment:?} (must match [A-Za-z0-9._-]+ and not start with '.')",
                    path.display()
                )
            }
            Self::DepthLimitExceeded { path, max_depth } => {
                write!(
                    f,
                    "dashboard path {} exceeds maximum nesting depth of {max_depth}",
                    path.display()
                )
            }
            Self::FileCountLimitExceeded { path, max_files } => {
                write!(
                    f,
                    "dashboard file {} exceeds maximum file count of {max_files}",
                    path.display()
                )
            }
            Self::TotalSizeLimitExceeded { path, max_bytes } => {
                write!(
                    f,
                    "dashboard file {} causes total size to exceed {max_bytes} bytes",
                    path.display()
                )
            }
            Self::UnsupportedExtension { path } => {
                write!(
                    f,
                    "dashboard file {} has an unsupported file extension",
                    path.display()
                )
            }
            Self::ChangedWhileLoading { path } => {
                write!(
                    f,
                    "dashboard path {} was replaced while it was being loaded",
                    path.display()
                )
            }
            Self::MissingIndexHtml { root } => {
                write!(
                    f,
                    "dashboard directory {} is missing required top-level index.html",
                    root.display()
                )
            }
        }
    }
}

impl std::error::Error for DashboardError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

struct DashboardFile {
    bytes: Bytes,
    content_type: &'static str,
    cache_control: &'static str,
}

/// Static dashboard files loaded once into memory at startup.
///
/// Serving strictly from an in-memory map keyed by exact relative path guarantees that
/// no request path ever touches the filesystem.
pub struct DashboardAssets {
    files: HashMap<String, DashboardFile>,
    total_bytes: usize,
}

impl DashboardAssets {
    /// Loads every file from `root` into memory, enforcing strict path, symlink, size,
    /// depth, file count, and extension checks.
    pub fn load(root: impl AsRef<Path>) -> Result<Self, DashboardError> {
        // The path is rebuilt from its components, which drops a trailing separator and a
        // trailing `.`: with either, the lookup below would follow a symbolic link and
        // report the directory behind it. A path ending in `..` is refused for the same
        // reason: it names whatever lies behind the component before it.
        let root: PathBuf = root.as_ref().components().collect();
        let root = root.as_path();
        if matches!(root.components().next_back(), Some(Component::ParentDir)) {
            return Err(DashboardError::RootEndsInParentDir {
                path: root.to_path_buf(),
            });
        }
        let meta = fs::symlink_metadata(root).map_err(|source| DashboardError::Io {
            path: root.to_path_buf(),
            source,
        })?;
        if meta.file_type().is_symlink() {
            return Err(DashboardError::SymlinkNotAllowed {
                path: root.to_path_buf(),
            });
        }
        if !meta.file_type().is_dir() {
            return Err(DashboardError::RootNotDirectory {
                path: root.to_path_buf(),
            });
        }

        let mut files = HashMap::new();
        let mut total_bytes: usize = 0;
        walk_dir(root, &meta, "", 0, &mut files, &mut total_bytes)?;

        if !files.contains_key("index.html") {
            return Err(DashboardError::MissingIndexHtml {
                root: root.to_path_buf(),
            });
        }

        Ok(Self { files, total_bytes })
    }

    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

/// True when `now` describes the very file-system object that `checked` described.
///
/// The loader judges a path with `symlink_metadata` and then opens it by name. Between the
/// two, the name could be pointed somewhere else (at a symbolic link, say). Comparing the
/// object's identity after opening shows that what was read is what was judged.
#[cfg(unix)]
fn is_same_object(checked: &fs::Metadata, now: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    checked.dev() == now.dev() && checked.ino() == now.ino()
}

#[cfg(not(unix))]
fn is_same_object(_checked: &fs::Metadata, _now: &fs::Metadata) -> bool {
    true
}

fn walk_dir(
    dir: &Path,
    dir_meta: &fs::Metadata,
    rel_prefix: &str,
    depth: usize,
    files: &mut HashMap<String, DashboardFile>,
    total_bytes: &mut usize,
) -> Result<(), DashboardError> {
    let entries = fs::read_dir(dir).map_err(|source| DashboardError::Io {
        path: dir.to_path_buf(),
        source,
    })?;

    for entry_res in entries {
        let entry = entry_res.map_err(|source| DashboardError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let entry_path = entry.path();
        let meta = fs::symlink_metadata(&entry_path).map_err(|source| DashboardError::Io {
            path: entry_path.clone(),
            source,
        })?;
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            return Err(DashboardError::SymlinkNotAllowed { path: entry_path });
        }
        if !file_type.is_file() && !file_type.is_dir() {
            return Err(DashboardError::UnsupportedFileType { path: entry_path });
        }

        let file_name = entry.file_name();
        let Some(segment) = file_name.to_str() else {
            return Err(DashboardError::InvalidPathSegment {
                path: entry_path,
                segment: file_name.to_string_lossy().into_owned(),
            });
        };
        if !is_valid_segment(segment) {
            return Err(DashboardError::InvalidPathSegment {
                path: entry_path,
                segment: segment.to_string(),
            });
        }

        let entry_depth = depth + 1;
        if entry_depth > MAX_DEPTH {
            return Err(DashboardError::DepthLimitExceeded {
                path: entry_path,
                max_depth: MAX_DEPTH,
            });
        }

        let rel_path = if rel_prefix.is_empty() {
            segment.to_string()
        } else {
            format!("{rel_prefix}/{segment}")
        };

        if file_type.is_dir() {
            walk_dir(
                &entry_path,
                &meta,
                &rel_path,
                entry_depth,
                files,
                total_bytes,
            )?;
            continue;
        }

        if files.len() >= MAX_FILES {
            return Err(DashboardError::FileCountLimitExceeded {
                path: entry_path,
                max_files: MAX_FILES,
            });
        }

        let Some(content_type) = content_type_for_filename(segment) else {
            return Err(DashboardError::UnsupportedExtension { path: entry_path });
        };

        let remaining = MAX_TOTAL_BYTES - *total_bytes;
        if meta.len() > remaining as u64 {
            return Err(DashboardError::TotalSizeLimitExceeded {
                path: entry_path,
                max_bytes: MAX_TOTAL_BYTES,
            });
        }

        let file = fs::File::open(&entry_path).map_err(|source| DashboardError::Io {
            path: entry_path.clone(),
            source,
        })?;
        // The size and the kind are judged again on the open file, and it must be the object
        // that was judged above: a name swapped for a symbolic link in between is refused.
        let opened_meta = file.metadata().map_err(|source| DashboardError::Io {
            path: entry_path.clone(),
            source,
        })?;
        if !opened_meta.file_type().is_file() || !is_same_object(&meta, &opened_meta) {
            return Err(DashboardError::ChangedWhileLoading { path: entry_path });
        }
        let mut buf = Vec::new();
        file.take((remaining as u64) + 1)
            .read_to_end(&mut buf)
            .map_err(|source| DashboardError::Io {
                path: entry_path.clone(),
                source,
            })?;
        if buf.len() > remaining {
            return Err(DashboardError::TotalSizeLimitExceeded {
                path: entry_path,
                max_bytes: MAX_TOTAL_BYTES,
            });
        }

        *total_bytes += buf.len();
        let cache_control = cache_control_for_path(&rel_path);
        files.insert(
            rel_path,
            DashboardFile {
                bytes: Bytes::from(buf),
                content_type,
                cache_control,
            },
        );
    }

    // The directory that was listed must still be the directory that was judged before it
    // was listed, and not a symbolic link put in its place meanwhile.
    let dir_meta_after = fs::symlink_metadata(dir).map_err(|source| DashboardError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    if !dir_meta_after.file_type().is_dir() || !is_same_object(dir_meta, &dir_meta_after) {
        return Err(DashboardError::ChangedWhileLoading {
            path: dir.to_path_buf(),
        });
    }

    Ok(())
}

fn is_valid_segment(segment: &str) -> bool {
    !segment.is_empty()
        && !segment.starts_with('.')
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn content_type_for_filename(filename: &str) -> Option<&'static str> {
    let (_, ext) = filename.rsplit_once('.')?;
    match ext {
        "html" => Some("text/html; charset=utf-8"),
        "js" => Some("text/javascript; charset=utf-8"),
        "css" => Some("text/css; charset=utf-8"),
        "svg" => Some("image/svg+xml"),
        "json" => Some("application/json"),
        "png" => Some("image/png"),
        "ico" => Some("image/x-icon"),
        "txt" => Some("text/plain; charset=utf-8"),
        "woff2" => Some("font/woff2"),
        _ => None,
    }
}

fn cache_control_for_path(rel_path: &str) -> &'static str {
    if rel_path.starts_with("assets/") {
        CACHE_CONTROL_IMMUTABLE
    } else {
        CACHE_CONTROL_NO_CACHE
    }
}

/// Returns true for `/admin` and `/admin/...` paths outside `/admin/api/`.
pub fn is_dashboard_path(raw_path: &str) -> bool {
    raw_path == DASHBOARD_ROOT
        || (raw_path.starts_with(DASHBOARD_PREFIX) && !admin::http::is_admin_api_path(raw_path))
}

/// Attaches the dashboard security headers (and default `Cache-Control: no-cache` if none
/// was already set) to a response.
pub fn with_security_headers(mut resp: Response<Full<Bytes>>) -> Response<Full<Bytes>> {
    let headers = resp.headers_mut();
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(DASHBOARD_CSP),
    );
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(
        CROSS_ORIGIN_OPENER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    if !headers.contains_key(CACHE_CONTROL) {
        headers.insert(
            CACHE_CONTROL,
            HeaderValue::from_static(CACHE_CONTROL_NO_CACHE),
        );
    }
    resp
}

/// Answers a dashboard request from the in-memory file map.
///
/// The caller must still apply [`with_security_headers`] to the response (handled centrally
/// in `http::handle_request` so timeouts and rate-limit responses receive them too).
pub fn serve_request(
    assets: &DashboardAssets,
    method: &Method,
    raw_path: &str,
) -> Response<Full<Bytes>> {
    if raw_path == DASHBOARD_ROOT {
        if *method == Method::GET || *method == Method::HEAD {
            let mut resp = Response::new(Full::new(Bytes::new()));
            *resp.status_mut() = StatusCode::PERMANENT_REDIRECT;
            let headers = resp.headers_mut();
            headers.insert(LOCATION, HeaderValue::from_static("/admin/"));
            headers.insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
            headers.insert(
                CACHE_CONTROL,
                HeaderValue::from_static(CACHE_CONTROL_NO_CACHE),
            );
            return resp;
        }
        return method_not_allowed_response();
    }

    let Some(rel_path) = raw_path.strip_prefix(DASHBOARD_PREFIX) else {
        return not_found_response();
    };

    let lookup_key = if rel_path.is_empty() {
        "index.html"
    } else {
        rel_path
    };

    let Some(file) = assets.files.get(lookup_key) else {
        return not_found_response();
    };

    if *method != Method::GET && *method != Method::HEAD {
        return method_not_allowed_response();
    }

    // `HEAD` gets the same answer as `GET`: hyper leaves the body out on the wire.
    let mut resp = Response::new(Full::new(file.bytes.clone()));
    *resp.status_mut() = StatusCode::OK;
    let headers = resp.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(file.content_type));
    if let Ok(len) = HeaderValue::from_str(&file.bytes.len().to_string()) {
        headers.insert(CONTENT_LENGTH, len);
    }
    headers.insert(CACHE_CONTROL, HeaderValue::from_static(file.cache_control));
    resp
}

fn method_not_allowed_response() -> Response<Full<Bytes>> {
    let mut resp = error_response(
        StatusCode::METHOD_NOT_ALLOWED,
        "METHOD_NOT_ALLOWED",
        "Method not allowed.",
        None,
    );
    resp.headers_mut()
        .insert(ALLOW, HeaderValue::from_static("GET, HEAD"));
    resp
}

fn not_found_response() -> Response<Full<Bytes>> {
    error_response(StatusCode::NOT_FOUND, "NOT_FOUND", "Not found.", None)
}

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt;

    use super::*;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "dunder-dashboard-test-{label}-{}",
                crate::random::random_hex::<8>().unwrap()
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn write_file(base: &Path, rel: &str, bytes: &[u8]) {
        let full = base.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(full, bytes).unwrap();
    }

    #[test]
    fn loads_valid_vite_shaped_directory() {
        let dir = TempDir::new("valid");
        write_file(&dir.path, "index.html", b"<!doctype html><html></html>");
        write_file(&dir.path, "assets/index-abc123.js", b"console.log('hi');");
        write_file(&dir.path, "assets/index-abc123.css", b"body{}");
        write_file(&dir.path, "favicon.svg", b"<svg></svg>");

        let assets = DashboardAssets::load(&dir.path).expect("valid directory must load");
        assert_eq!(assets.file_count(), 4);
        assert_eq!(
            assets.files["index.html"].content_type,
            "text/html; charset=utf-8"
        );
        assert_eq!(
            assets.files["index.html"].cache_control,
            CACHE_CONTROL_NO_CACHE
        );
        assert_eq!(
            assets.files["assets/index-abc123.js"].content_type,
            "text/javascript; charset=utf-8"
        );
        assert_eq!(
            assets.files["assets/index-abc123.js"].cache_control,
            CACHE_CONTROL_IMMUTABLE
        );
        assert_eq!(
            assets.files["assets/index-abc123.css"].content_type,
            "text/css; charset=utf-8"
        );
        assert_eq!(
            assets.files["assets/index-abc123.css"].cache_control,
            CACHE_CONTROL_IMMUTABLE
        );
        assert_eq!(assets.files["favicon.svg"].content_type, "image/svg+xml");
        assert_eq!(
            assets.files["favicon.svg"].cache_control,
            CACHE_CONTROL_NO_CACHE
        );
    }

    #[test]
    fn refuses_missing_index_html() {
        let dir = TempDir::new("no-index");
        write_file(&dir.path, "assets/app.js", b"console.log(1);");

        let err = DashboardAssets::load(&dir.path).err().unwrap();
        assert!(matches!(err, DashboardError::MissingIndexHtml { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new("symlink");
        write_file(&dir.path, "index.html", b"<html></html>");
        symlink(dir.path.join("index.html"), dir.path.join("link.html")).unwrap();

        let err = DashboardAssets::load(&dir.path).err().unwrap();
        assert!(matches!(err, DashboardError::SymlinkNotAllowed { .. }));

        // Also refuse a symlinked root directory itself.
        let link_root = TempDir::new("symlink-root-parent");
        let root_link = link_root.path.join("dist");
        symlink(&dir.path, &root_link).unwrap();
        let err = DashboardAssets::load(&root_link).err().unwrap();
        assert!(matches!(err, DashboardError::SymlinkNotAllowed { .. }));

        // However the path to it is written: with a trailing separator or `.` the operating
        // system would follow the link and report the directory behind it.
        for suffix in ["/", "//", "/.", "/./"] {
            let written = format!("{}{suffix}", root_link.display());
            let err = DashboardAssets::load(&written).err().unwrap();
            assert!(
                matches!(err, DashboardError::SymlinkNotAllowed { .. }),
                "{written}: {err}"
            );
        }
        let written = format!("{}/sub/..", root_link.display());
        let err = DashboardAssets::load(&written).err().unwrap();
        assert!(matches!(err, DashboardError::RootEndsInParentDir { .. }));

        // The same spellings of a real directory load.
        for suffix in ["/", "/."] {
            let real = TempDir::new("real-root");
            write_file(&real.path, "index.html", b"<html></html>");
            let written = format!("{}{suffix}", real.path.display());
            assert_eq!(DashboardAssets::load(&written).unwrap().file_count(), 1);
        }
    }

    #[test]
    fn refuses_bad_segment_names_and_leading_dots() {
        let dot = TempDir::new("leading-dot");
        write_file(&dot.path, "index.html", b"<html></html>");
        write_file(&dot.path, ".hidden.txt", b"secret");
        let err = DashboardAssets::load(&dot.path).err().unwrap();
        assert!(matches!(err, DashboardError::InvalidPathSegment { .. }));

        let space = TempDir::new("bad-char");
        write_file(&space.path, "index.html", b"<html></html>");
        write_file(&space.path, "bad name.js", b"1;");
        let err = DashboardAssets::load(&space.path).err().unwrap();
        assert!(matches!(err, DashboardError::InvalidPathSegment { .. }));
    }

    #[test]
    fn refuses_unknown_extension() {
        let dir = TempDir::new("bad-ext");
        write_file(&dir.path, "index.html", b"<html></html>");
        write_file(&dir.path, "assets/app.js.map", b"{}");

        let err = DashboardAssets::load(&dir.path).err().unwrap();
        assert!(matches!(err, DashboardError::UnsupportedExtension { .. }));
    }

    #[test]
    fn refuses_too_many_files() {
        let dir = TempDir::new("too-many-files");
        write_file(&dir.path, "index.html", b"<html></html>");
        for i in 0..MAX_FILES {
            write_file(&dir.path, &format!("assets/f{i}.txt"), b"x");
        }

        let err = DashboardAssets::load(&dir.path).err().unwrap();
        assert!(matches!(err, DashboardError::FileCountLimitExceeded { .. }));
    }

    #[test]
    fn refuses_total_size_over_limit() {
        let dir = TempDir::new("too-large");
        write_file(&dir.path, "index.html", b"<html></html>");
        write_file(&dir.path, "assets/big.js", &vec![b'a'; MAX_TOTAL_BYTES]);

        let err = DashboardAssets::load(&dir.path).err().unwrap();
        assert!(matches!(err, DashboardError::TotalSizeLimitExceeded { .. }));
    }

    #[test]
    fn refuses_depth_over_limit() {
        let dir = TempDir::new("too-deep");
        write_file(&dir.path, "index.html", b"<html></html>");
        // MAX_DEPTH = 8; 8 directories + 1 file = 9 segments -> refused.
        write_file(&dir.path, "a/b/c/d/e/f/g/h/file.txt", b"deep");

        let err = DashboardAssets::load(&dir.path).err().unwrap();
        assert!(matches!(err, DashboardError::DepthLimitExceeded { .. }));
    }

    fn assert_security_headers(resp: &Response<Full<Bytes>>) {
        let h = resp.headers();
        assert_eq!(h.get(CONTENT_SECURITY_POLICY).unwrap(), DASHBOARD_CSP);
        assert_eq!(h.get(X_CONTENT_TYPE_OPTIONS).unwrap(), "nosniff");
        assert_eq!(h.get(X_FRAME_OPTIONS).unwrap(), "DENY");
        assert_eq!(h.get(REFERRER_POLICY).unwrap(), "no-referrer");
        assert_eq!(h.get(CROSS_ORIGIN_OPENER_POLICY).unwrap(), "same-origin");
        assert!(h.contains_key(CACHE_CONTROL));
    }

    #[tokio::test]
    async fn serves_exact_paths_headers_redirects_head_and_errors() {
        let dir = TempDir::new("serve");
        let index_bytes = b"<!doctype html><html><body>hi</body></html>";
        let js_bytes = b"export const x = 1;";
        let icon_bytes = b"<svg/>";
        write_file(&dir.path, "index.html", index_bytes);
        write_file(&dir.path, "assets/app-1234.js", js_bytes);
        write_file(&dir.path, "favicon.svg", icon_bytes);

        let assets = DashboardAssets::load(&dir.path).unwrap();

        // /admin redirects 308 -> /admin/ with security headers.
        let redir = with_security_headers(serve_request(&assets, &Method::GET, "/admin"));
        assert_eq!(redir.status(), StatusCode::PERMANENT_REDIRECT);
        assert_eq!(redir.headers().get(LOCATION).unwrap(), "/admin/");
        assert_eq!(
            redir.headers().get(CACHE_CONTROL).unwrap(),
            CACHE_CONTROL_NO_CACHE
        );
        assert_security_headers(&redir);

        // /admin/ serves index.html with no-cache.
        let idx = with_security_headers(serve_request(&assets, &Method::GET, "/admin/"));
        assert_eq!(idx.status(), StatusCode::OK);
        assert_eq!(
            idx.headers().get(CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            idx.headers().get(CACHE_CONTROL).unwrap(),
            CACHE_CONTROL_NO_CACHE
        );
        assert_eq!(
            idx.headers().get(CONTENT_LENGTH).unwrap(),
            &index_bytes.len().to_string()
        );
        assert_security_headers(&idx);
        let idx_body = idx.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(idx_body.as_ref(), index_bytes);

        // HEAD on /admin/ is answered exactly like GET (hyper leaves the body out on the
        // wire), so its headers, Content-Length included, are those of GET.
        let head_idx = with_security_headers(serve_request(&assets, &Method::HEAD, "/admin/"));
        assert_eq!(head_idx.status(), StatusCode::OK);
        assert_eq!(
            head_idx.headers().get(CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            head_idx.headers().get(CONTENT_LENGTH).unwrap(),
            &index_bytes.len().to_string()
        );
        assert_security_headers(&head_idx);
        let head_body = head_idx.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(head_body.as_ref(), index_bytes);

        // Assets under assets/ get immutable cache control.
        let js = with_security_headers(serve_request(
            &assets,
            &Method::GET,
            "/admin/assets/app-1234.js",
        ));
        assert_eq!(js.status(), StatusCode::OK);
        assert_eq!(
            js.headers().get(CONTENT_TYPE).unwrap(),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(
            js.headers().get(CACHE_CONTROL).unwrap(),
            CACHE_CONTROL_IMMUTABLE
        );
        assert_security_headers(&js);

        // Other top-level files get no-cache.
        let svg = with_security_headers(serve_request(&assets, &Method::GET, "/admin/favicon.svg"));
        assert_eq!(svg.status(), StatusCode::OK);
        assert_eq!(svg.headers().get(CONTENT_TYPE).unwrap(), "image/svg+xml");
        assert_eq!(
            svg.headers().get(CACHE_CONTROL).unwrap(),
            CACHE_CONTROL_NO_CACHE
        );
        assert_security_headers(&svg);

        // Disallowed method on existing paths -> 405 with Allow: GET, HEAD and security headers.
        for path in ["/admin", "/admin/", "/admin/assets/app-1234.js"] {
            let resp = with_security_headers(serve_request(&assets, &Method::POST, path));
            assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
            assert_eq!(resp.headers().get(ALLOW).unwrap(), "GET, HEAD");
            assert_security_headers(&resp);
        }

        // Exact match only: traversal, encodings, double slash, trailing slash, unknown -> 404.
        for bad in [
            "/admin/../index.html",
            "/admin/assets/../index.html",
            "/admin/%2e%2e/index.html",
            "/admin/assets/%61pp-1234.js",
            "/admin//index.html",
            "/admin/assets//app-1234.js",
            "/admin/favicon.svg/",
            "/admin/requests/12",
            "/admin/does-not-exist",
        ] {
            let resp = with_security_headers(serve_request(&assets, &Method::GET, bad));
            assert_eq!(
                resp.status(),
                StatusCode::NOT_FOUND,
                "expected 404 for {bad}"
            );
            assert_security_headers(&resp);
        }

        // Dashboard path matcher excludes /admin/api/.
        assert!(is_dashboard_path("/admin"));
        assert!(is_dashboard_path("/admin/"));
        assert!(is_dashboard_path("/admin/assets/app.js"));
        assert!(!is_dashboard_path("/admin/api/overview"));
        assert!(!is_dashboard_path("/admin/api/"));
        assert!(!is_dashboard_path("/admin2"));
        assert!(!is_dashboard_path("/api/v1/info"));
    }
}
