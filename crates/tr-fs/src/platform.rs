//! Where each system keeps settings, downloads and shared data.

use std::path::{Path, PathBuf};

type Env<'a> = dyn Fn(&str) -> Option<String> + 'a;

/// Reads environment variables. Tests supply their own.
pub struct Platform<'a> {
    env: Box<Env<'a>>,
}

impl Default for Platform<'_> {
    fn default() -> Self {
        Self::new(|key| std::env::var(key).ok())
    }
}

impl<'a> Platform<'a> {
    pub fn new(env: impl Fn(&str) -> Option<String> + 'a) -> Self {
        Self { env: Box::new(env) }
    }

    /// An empty variable counts as missing.
    fn path(&self, key: &str) -> Option<PathBuf> {
        (self.env)(key).filter(|value| !value.is_empty()).map(PathBuf::from)
    }

    fn home(&self) -> PathBuf {
        self.path("HOME").or_else(std::env::home_dir).unwrap_or_default()
    }

    fn xdg_config_home(&self) -> PathBuf {
        self.path("XDG_CONFIG_HOME").unwrap_or_else(|| self.home().join(".config"))
    }

    /// `app_name` keeps the daemon and the desktop apps apart.
    #[must_use]
    pub fn config_dir(&self, app_name: &str) -> PathBuf {
        if let Some(path) = self.path("TRANSMISSION_HOME") {
            return path;
        }
        #[cfg(target_os = "macos")]
        let parent = self.home().join("Library/Application Support");
        #[cfg(windows)]
        let parent = known_folder::local_app_data().unwrap_or_default();
        #[cfg(not(any(target_os = "macos", windows)))]
        let parent = self.xdg_config_home();
        parent.join(app_name)
    }

    #[must_use]
    pub fn download_dir(&self) -> PathBuf {
        if let Some(path) = self.xdg_user_dir("XDG_DOWNLOAD_DIR") {
            return path;
        }
        #[cfg(windows)]
        if let Some(path) = known_folder::downloads() {
            return path;
        }
        self.home().join("Downloads")
    }

    /// Reads a line such as `XDG_DOWNLOAD_DIR="$HOME/Downloads"` from `user-dirs.dirs`.
    fn xdg_user_dir(&self, key: &str) -> Option<PathBuf> {
        let text = std::fs::read_to_string(self.xdg_config_home().join("user-dirs.dirs")).ok()?;
        let (_, rest) = text.split_once(&format!("{key}=\""))?;
        let (value, _) = rest.split_once('"')?;
        let value = value.replacen("$HOME", &self.home().to_string_lossy(), 1);
        (!value.is_empty()).then(|| value.into())
    }

    /// The folder with the web interface, or `None` if it is not installed.
    ///
    /// `config_dir` is searched as well if it is given. Only the macOS app does that.
    #[must_use]
    pub fn web_dir(&self, config_dir: Option<&Path>) -> Option<PathBuf> {
        if let Some(path) = self.path("CLUTCH_HOME").or_else(|| self.path("TRANSMISSION_WEB_HOME"))
        {
            return Some(path);
        }

        let config_dir = config_dir.map(|path| path.join("public_html"));
        config_dir
            .into_iter()
            .chain(self.web_dir_candidates())
            .find(|path| path.join("index.html").exists())
    }

    #[cfg(windows)]
    fn web_dir_candidates(&self) -> Vec<PathBuf> {
        let folders = [
            known_folder::local_app_data(),
            known_folder::roaming_app_data(),
            known_folder::program_data(),
        ];
        let mut paths: Vec<_> = folders
            .into_iter()
            .flatten()
            .map(|path| path.join("Transmission").join("public_html"))
            .collect();
        paths.extend(program_folder().map(|path| path.join("public_html")));
        paths
    }

    #[cfg(not(windows))]
    fn web_dir_candidates(&self) -> Vec<PathBuf> {
        let installed = option_env!("TR_DATA_DIR").unwrap_or("/usr/local/share");
        let data_home =
            self.path("XDG_DATA_HOME").unwrap_or_else(|| self.home().join(".local/share"));
        let data_dirs = (self.env)("XDG_DATA_DIRS").unwrap_or_default();
        let folders = [installed]
            .into_iter()
            .chain(data_dirs.split(':').map(str::trim))
            .chain(["/usr/local/share", "/usr/share"])
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        let mut paths: Vec<_> = [data_home]
            .into_iter()
            .chain(folders)
            .map(|path| path.join("transmission/public_html"))
            .collect();
        if cfg!(target_os = "macos") {
            // Inside an application bundle.
            let resources = program_folder().map(|path| path.join("../Resources/public_html"));
            paths.splice(..0, resources);
        }
        paths
    }
}

fn program_folder() -> Option<PathBuf> {
    std::env::current_exe().ok()?.parent().map(Path::to_owned)
}

/// Sets which permissions new files do not get. Windows has nothing like this.
pub fn set_umask(mask: u32) {
    #[cfg(unix)]
    crate::sys::set_umask(mask);
    #[cfg(windows)]
    let _ = mask;
}

/// Lets this process have as many open files and connections as a busy session needs. The usual
/// limit of 1024 on Linux is for programs that cannot handle more. Windows has no such limit.
pub fn raise_open_file_limit() {
    #[cfg(unix)]
    {
        // macOS may refuse the first one.
        let limits = [65_536, 10_240];
        match limits.into_iter().map(crate::sys::raise_open_file_limit).find(Result::is_ok) {
            Some(Ok(limit)) => log::debug!("Up to {limit} files and connections can be open"),
            _ => log::warn!("Couldn't raise the limit for open files"),
        }
    }
}

/// Returns the space that we can use on a disk, and the size of the whole disk.
pub fn disk_space(path: &Path) -> std::io::Result<(u64, u64)> {
    crate::sys::disk_space(path)
}

/// Where running sessions leave a file that names their RPC session.
#[must_use]
pub fn session_id_dir() -> PathBuf {
    #[cfg(windows)]
    {
        let path = known_folder::program_data().unwrap_or_default().join("Transmission");
        let _ = std::fs::create_dir_all(&path);
        path
    }
    #[cfg(not(windows))]
    "/tmp".into()
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod known_folder {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::ptr;

    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{
        FOLDERID_Downloads, FOLDERID_LocalAppData, FOLDERID_ProgramData, FOLDERID_RoamingAppData,
        KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath,
    };
    use windows_sys::core::GUID;

    fn get(id: &GUID) -> Option<PathBuf> {
        let mut text = ptr::null_mut();
        // SAFETY: On success `text` points to a string that ends with zero. It must be freed in
        // either case, and freeing a null pointer is allowed.
        unsafe {
            let result = SHGetKnownFolderPath(
                id,
                KF_FLAG_DONT_VERIFY as u32,
                ptr::null_mut(),
                &raw mut text,
            );
            let path = (result == 0 && !text.is_null()).then(|| {
                let len = (0..).take_while(|i| *text.add(*i) != 0).count();
                OsString::from_wide(std::slice::from_raw_parts(text, len)).into()
            });
            CoTaskMemFree(text.cast());
            path
        }
    }

    pub fn downloads() -> Option<PathBuf> {
        get(&FOLDERID_Downloads)
    }

    pub fn local_app_data() -> Option<PathBuf> {
        get(&FOLDERID_LocalAppData)
    }

    pub fn program_data() -> Option<PathBuf> {
        get(&FOLDERID_ProgramData)
    }

    pub fn roaming_app_data() -> Option<PathBuf> {
        get(&FOLDERID_RoamingAppData)
    }
}
