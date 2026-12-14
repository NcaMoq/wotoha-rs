use std::{
    env,
    fs::File,
    io::{self, BufRead, BufReader, BufWriter},
    path::PathBuf,
    process::ExitCode,
};

use wotoha_telemetry::{
    PlaybackEvent, deterministic_source_id, export_jsonl, generate_guild_recap,
    generate_user_recap, import_events, legacy::parse_legacy_files, outbox_count,
    target_delivery_counts,
};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("wotoha-telemetry: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let Some(command) = args.next() else {
        return Err(usage().into());
    };
    match command.to_string_lossy().as_ref() {
        "import-legacy" => {
            let database = args
                .next()
                .map(PathBuf::from)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, usage()))?;
            let sources = args.map(PathBuf::from).collect::<Vec<_>>();
            if sources.is_empty() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, usage()).into());
            }
            let events = parse_legacy_files(&sources)?;
            let source_id = deterministic_source_id(&events);
            let inserted = import_events(&database, &source_id, &events)?;
            println!(
                "{{\"source_id\":{},\"parsed\":{},\"inserted\":{},\"outbox_pending\":{}}}",
                serde_json::to_string(&source_id)?,
                events.len(),
                inserted,
                outbox_count(&database)?,
            );
        }
        "import-jsonl" => {
            let database = args
                .next()
                .map(PathBuf::from)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, usage()))?;
            let input = args
                .next()
                .map(PathBuf::from)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, usage()))?;
            if args.next().is_some() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, usage()).into());
            }
            let events = read_jsonl_events(&input)?;
            let source_id = deterministic_source_id(&events);
            let inserted = import_events(&database, &source_id, &events)?;
            println!(
                "{{\"source_id\":{},\"parsed\":{},\"inserted\":{},\"outbox_pending\":{}}}",
                serde_json::to_string(&source_id)?,
                events.len(),
                inserted,
                outbox_count(&database)?,
            );
        }
        "export" => {
            let database = args
                .next()
                .map(PathBuf::from)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, usage()))?;
            let output = args.next().map(PathBuf::from);
            if args.next().is_some() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, usage()).into());
            }
            let count = if let Some(output) = output {
                let file = File::create(output)?;
                export_jsonl(&database, BufWriter::new(file))?
            } else {
                export_jsonl(&database, io::stdout().lock())?
            };
            eprintln!("exported {count} outbox events; rows were retained");
        }
        "count" => {
            let database = args
                .next()
                .map(PathBuf::from)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, usage()))?;
            if args.next().is_some() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, usage()).into());
            }
            println!("{}", outbox_count(database)?);
        }
        "target-count" => {
            let database = args
                .next()
                .map(PathBuf::from)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, usage()))?;
            let target = args
                .next()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, usage()))?
                .to_string_lossy()
                .into_owned();
            if args.next().is_some() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, usage()).into());
            }
            let (delivered, pending, dead_letter) = target_delivery_counts(database, &target)?;
            println!(
                "{{\"target\":{},\"delivered\":{},\"pending\":{},\"dead_letter\":{}}}",
                serde_json::to_string(&target)?,
                delivered,
                pending,
                dead_letter
            );
        }
        "recap-guild" => {
            let database = args
                .next()
                .map(PathBuf::from)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, usage()))?;
            let guild_id = args
                .next()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, usage()))?
                .to_string_lossy()
                .into_owned();
            let year = args
                .next()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, usage()))?
                .to_string_lossy()
                .parse::<i32>()?;
            if args.next().is_some() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, usage()).into());
            }
            println!(
                "{}",
                serde_json::to_string(&generate_guild_recap(database, &guild_id, year)?)?
            );
        }
        "recap-user" => {
            let database = args
                .next()
                .map(PathBuf::from)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, usage()))?;
            let guild_id = args
                .next()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, usage()))?
                .to_string_lossy()
                .into_owned();
            let user_id = args
                .next()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, usage()))?
                .to_string_lossy()
                .into_owned();
            let year = args
                .next()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, usage()))?
                .to_string_lossy()
                .parse::<i32>()?;
            if args.next().is_some() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, usage()).into());
            }
            println!(
                "{}",
                serde_json::to_string(&generate_user_recap(database, &guild_id, &user_id, year)?)?
            );
        }
        _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, usage()).into()),
    }
    Ok(())
}

fn read_jsonl_events(path: &PathBuf) -> Result<Vec<PlaybackEvent>, Box<dyn std::error::Error>> {
    let file = File::open(path)?;
    let mut events = Vec::new();
    for (index, line) in BufReader::new(file).lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let event = serde_json::from_str(&line).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid playback event JSON at line {}: {error}", index + 1),
            )
        })?;
        events.push(event);
    }
    if events.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "JSONL contains no playback events",
        )
        .into());
    }
    Ok(events)
}

fn usage() -> String {
    "usage: wotoha-telemetry import-legacy DB FILE... | import-jsonl DB JSONL | export DB [JSONL] | count DB | target-count DB TARGET | recap-guild DB GUILD YEAR | recap-user DB GUILD USER YEAR".to_owned()
}
