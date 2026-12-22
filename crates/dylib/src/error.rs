use std::io;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::string::FromUtf8Error;

pub(crate) use because::Context;

/// Result type returned by `dylib`.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Error returned while probing dynamic library dependencies.
#[derive(because::Error)]
pub struct Error {
    message: Message,
    source: Option<Box<Source>>,
}

#[derive(Debug, because::Source)]
enum Source {
    Io(io::Error),
    Elf(elf::ParseError),
    Utf8(FromUtf8Error),
}

#[derive(because::Message)]
pub(crate) enum Message {
    #[message("Opening {0}")]
    OpenFile(PathBuf),
    #[message("Reading the start of the file")]
    ReadStart,
    #[message("Opening ELF stream")]
    OpenElfStream,
    #[message("Reading the libraries needed by the ELF file")]
    ReadNeeded,
    #[message("Reading the symbol versions needed by the ELF file")]
    ReadVersions,
    #[message("Spawning {program}")]
    Spawning { program: &'static str },
    #[message("Writing input to {program}")]
    WritingInput { program: &'static str },
    #[message("Waiting for {program}")]
    Waiting { program: &'static str },
    #[message("{program} exited with {status}")]
    CommandExited {
        program: &'static str,
        status: ExitStatus,
    },
    #[message("Decoding output from {program}")]
    DecodingOutput { program: &'static str },
}
