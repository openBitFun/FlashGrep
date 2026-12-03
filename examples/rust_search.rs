use std::{io, path::PathBuf};

use flashgrep::Repository;

fn main() -> flashgrep::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let (Some(path), Some(pattern), None) = (args.next(), args.next(), args.next()) else {
        return Err(
            io::Error::new(io::ErrorKind::InvalidInput, "usage: rust_search PATH REGEX").into(),
        );
    };

    let pattern = pattern.into_string().map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, "the regex must be valid UTF-8")
    })?;
    let repo = Repository::open(PathBuf::from(path))?;
    for hit in repo.search(&pattern)? {
        println!("{}:{}", hit.path, hit.line_number);
    }
    Ok(())
}
