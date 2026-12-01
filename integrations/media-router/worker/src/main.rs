use std::path::Path;

use anyhow::{Context, Result, bail};
use fluxdown_media_animation::{self as animation, GifOptions};

fn main() {
    if let Err(error) = run() {
        let io_error = error.downcast_ref::<std::io::Error>().or_else(|| {
            match error.downcast_ref::<fluxdown_media_jpeg::Error>() {
                Some(fluxdown_media_jpeg::Error::Io { source, .. }) => Some(source),
                _ => None,
            }
        });
        let code = match io_error.map(std::io::Error::kind) {
            Some(std::io::ErrorKind::AlreadyExists) => "exists",
            Some(std::io::ErrorKind::NotFound) => "missing",
            Some(std::io::ErrorKind::PermissionDenied) => "permission",
            _ if matches!(
                error.downcast_ref::<fluxdown_media_jpeg::Error>(),
                Some(fluxdown_media_jpeg::Error::NoReconstruction)
            ) =>
            {
                "unsupported"
            }
            _ => "failed",
        };
        eprintln!("{{\"error\":\"{code}\"}}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() == 1 && args[0] == "--version" {
        println!("pemia-media-router 1");
        return Ok(());
    }
    if args.len() == 1 && args[0] == "--self-test" {
        let source = include_bytes!("self-test.jpg");
        let encoded = fluxdown_media_jpeg::transcode_jpeg(source, 3)?;
        anyhow::ensure!(fluxdown_media_jpeg::reconstruct_jpeg(&encoded, source.len())? == source);
        println!("pemia-media-router 1 ok");
        return Ok(());
    }
    let operation = args
        .first()
        .and_then(|arg| arg.to_str())
        .context("missing operation")?;
    let input = Path::new(args.get(1).context("missing input")?);
    let output = || args.get(2).map(Path::new).context("missing output");
    let value = match operation {
        "jpeg-optimize" if args.len() == 3 => {
            let outcome = match fluxdown_media_jpeg::optimize(input, output()?)? {
                fluxdown_media_jpeg::Outcome::Optimized => "optimized",
                fluxdown_media_jpeg::Outcome::NotSmaller => "source_retained",
            };
            serde_json::json!({ "outcome": outcome })
        }
        "jpeg-convert" if args.len() == 3 => {
            fluxdown_media_jpeg::convert(input, output()?)?;
            serde_json::Value::Null
        }
        "jpeg-verify" if args.len() == 3 => {
            fluxdown_media_jpeg::verify_conversion(input, output()?)?;
            serde_json::Value::Null
        }
        "jpeg-restore" if args.len() == 3 => {
            fluxdown_media_jpeg::restore(input, output()?)?;
            serde_json::Value::Null
        }
        "inspect-ugoira" if args.len() == 2 => animation::inspect_ugoira(input)?,
        "has-ugoira" if args.len() == 2 => animation::has_ugoira_metadata(input)?.into(),
        "gif" if args.len() == 3 => animation::explore_gif(
            input,
            output()?,
            &GifOptions {
                search_seconds: 20,
                limit_search_work: true,
                allow_rounding: true,
                ..Default::default()
            },
        )?,
        "exact-gif" | "animation-optimize" if args.len() == 3 => animation::explore_gif(
            input,
            output()?,
            &GifOptions {
                backend: "gifski".into(),
                quality: Some(100),
                search_seconds: 5,
                limit_search_work: true,
                exact_fidelity: true,
                require_smaller: operation == "animation-optimize",
                ..Default::default()
            },
        )?,
        "apng" if args.len() == 3 => {
            animation::export_apng(input, output()?)?;
            serde_json::Value::Null
        }
        "pack-ugoira" if args.len() == 3 => animation::pack_ugoira(input, output()?)?,
        "restore-ugoira" if args.len() == 3 => animation::restore_ugoira(input, output()?)?,
        _ => bail!("invalid operation or argument count"),
    };
    let result = if operation == "animation-optimize" && value["status"] == "converted" {
        serde_json::json!({ "outcome": "optimized", "source_bytes": value["source_bytes"], "output_bytes": value["output_bytes"] })
    } else {
        value
    };
    println!("{}", serde_json::to_string(&result)?);
    Ok(())
}
