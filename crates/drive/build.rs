//! The ordinary workspace build needs no Node installation. The bundle command
//! builds the UI first and explicitly supplies its output for this invocation.
#![forbid(unsafe_code)]

#[path = "../drive-web/src/public.rs"]
mod public;

use std::env;
use std::fs::File;
use std::io::{self, Write};
use std::path::PathBuf;

fn main() -> io::Result<()> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../drive-web/src/public.rs");
    println!("cargo:rerun-if-env-changed=DRIVE_EMBED_WEB");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("web.rs");
    let mut code = File::create(out)?;
    writeln!(code, "&[")?;
    if let Some(dir) = env::var_os("DRIVE_EMBED_WEB") {
        let root = PathBuf::from(dir).canonicalize()?;
        println!("cargo:rerun-if-changed={}", root.display());
        for name in public::files(&root)? {
            let path = root.join(&name);
            writeln!(code, "({name:?}, include_bytes!({path:?})),")?;
        }
    }
    writeln!(code, "]")
}
