//! Small C++ programs that use the libraries of the C++ version.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::root;

/// A program in `tests/interop/cpp`.
pub struct Program {
    /// File name without `.cpp`.
    pub name: &'static str,
    /// Relative to `transmission/`.
    pub includes: &'static [&'static str],
    /// Relative to `build/cpp/`.
    pub libraries: &'static [&'static str],
}

impl Program {
    /// Compiles the program if its source is newer, and returns its path.
    ///
    /// # Panics
    ///
    /// If it cannot be compiled, most likely because the C++ version was not built.
    #[must_use]
    pub fn build(&self) -> PathBuf {
        let source = root().join("tests/interop/cpp").join(self.name).with_extension("cpp");
        let folder = root().join("build/interop");
        let program = folder.join(self.name);
        let modified = |path: &Path| path.metadata().and_then(|data| data.modified()).ok();
        if modified(&program) > modified(&source) {
            return program;
        }
        std::fs::create_dir_all(&folder).expect("build folder");
        // Tests run in parallel and may build the same program.
        let partial = folder.join(format!("{}.{}", self.name, std::process::id()));
        let status = Command::new("c++")
            .args(["-std=c++20", "-O1", "-DPOSIX", "-o"])
            .arg(&partial)
            .arg(&source)
            .args(
                self.includes
                    .iter()
                    .map(|path| format!("-I{}", root().join("transmission").join(path).display())),
            )
            .args(self.libraries.iter().map(|path| root().join("build/cpp").join(path)))
            .status()
            .expect("a C++ compiler");
        assert!(status.success(), "cannot compile {}", source.display());
        std::fs::rename(&partial, &program).expect("rename");
        program
    }
}
