//! Standalone offline provider. Preserve request bytes without parsing their JSON numbers.
use std::env;
use std::error::Error;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Read, Write};

fn main() -> Result<(), Box<dyn Error>> {
    let executable = env::current_exe()?;
    let driver = executable.file_stem().ok_or("missing executable name")?;
    fs::write("driver", driver.to_string_lossy().as_bytes())?;
    let mut invocations = OpenOptions::new()
        .create(true)
        .append(true)
        .open("driver-invocations")?;
    writeln!(invocations, "{}", driver.to_string_lossy())?;
    let mode = env::var("ANIX_PROVIDER_MODE")?;
    let mut fields = File::create("provider-env")?;
    for key in [
        "ANIX_PROVIDER_MODE",
        "ANIX_MODEL",
        "ANIX_PROVIDER_BASE_URL",
        "ANIX_PROVIDER_API_KEY",
        "ANIX_PROVIDER_TIMEOUT_SEC",
    ] {
        writeln!(fields, "{key}={}", env::var(key)?)?;
    }

    let mut wire = OpenOptions::new().create(true).append(true).open("wire")?;
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut request = Vec::new();
    loop {
        request.clear();
        let size = match mode.as_str() {
            "oneshot" => input.read_to_end(&mut request)?,
            "coprocess" => input.read_until(b'\n', &mut request)?,
            _ => return Err("unexpected provider mode".into()),
        };
        if size == 0 {
            break;
        }
        wire.write_all(&request)?;
        wire.flush()?;
        writeln!(output, r#"{{"type":"text_delta","text":"fixture reply"}}"#)?;
        writeln!(output, r#"{{"type":"done","finish_reason":"stop"}}"#)?;
        output.flush()?;
        if mode == "oneshot" {
            break;
        }
    }
    Ok(())
}
