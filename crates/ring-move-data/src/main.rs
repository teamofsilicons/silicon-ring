//! ring-move-data: copies Ring's records from the old SQLite database to Postgres, and audio
//! files that ring-media kept on its disk to S3. It only reads the old files, writes nothing of a
//! row's contents or of the database's address anywhere, and compares both sides at the end.

mod media;
mod postgres;
mod source;
mod tables;

use std::{path::PathBuf, process::ExitCode, time::Instant};

use anyhow::{Context, Result, bail};

use crate::source::Source;

const HELP: &str = "\
ring-move-data: copies Silicon Ring's SQLite records to Postgres, and kept audio files to S3

Usage: ring-move-data --from <ring.sqlite3> [--check-only] [--with-running-calls]
       ring-move-data --media-dir <folder> [--check-only]

  --from <file>          the old database: a backup, or the file itself with its -wal next to it
                         (stop the old ring-server first). It is only read
  --media-dir <folder>   ring-media's old data folder: audio it could not store goes to S3, under
                         kept/. The originals stay
  --check-only           copy nothing, only compare both sides
  --with-running-calls   go on although some calls are not over

The tables must exist: run `ring-server migrate` first. Everything is copied in one transaction, so
a run that stops leaves nothing behind, and a second run adds only what is missing. A row that is
already there with other contents stops the command; it is never overwritten.

Environment:
  DATABASE_URL           the Postgres database, for --from
  RING_S3_BUCKET, RING_S3_PREFIX, AWS_REGION   where files go, for --media-dir
  TMPDIR                 has room for a copy of the old database (default /tmp)

Exit code: 0 when both sides are the same, 1 when not or when something failed, 2 for wrong usage.
";

#[derive(Default)]
struct Options {
    from: Option<PathBuf>,
    media_dir: Option<PathBuf>,
    check_only: bool,
    running_calls: bool,
}

fn options() -> Result<Options, String> {
    let mut options = Options::default();
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        let mut path = || args.next().map(PathBuf::from).ok_or("a path is missing");
        match arg.to_str() {
            Some("--from") => options.from = Some(path()?),
            Some("--media-dir") => options.media_dir = Some(path()?),
            Some("--check-only") => options.check_only = true,
            Some("--with-running-calls") => options.running_calls = true,
            _ => return Err(format!("unexpected argument {arg:?}")),
        }
    }
    if options.from.is_none() && options.media_dir.is_none() {
        return Err("--from or --media-dir is required".into());
    }
    Ok(options)
}

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("-V" | "--version") => {
            println!("ring-move-data {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Some("-h" | "--help") => {
            print!("{HELP}");
            return ExitCode::SUCCESS;
        }
        _ => {}
    }
    let options = match options() {
        Ok(options) => options,
        Err(e) => {
            eprintln!("ring-move-data: {e}\n\n{HELP}");
            return ExitCode::from(2);
        }
    };
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("ring-move-data: cannot start: {e}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(async {
        // Ending the work here, instead of being ended, also removes the scratch copy.
        tokio::select! {
            result = run(&options) => result,
            _ = stopped() => bail!("stopped before it was finished; nothing of this run was kept in Postgres"),
        }
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ring-move-data: {e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn stopped() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

async fn run(options: &Options) -> Result<()> {
    if options.from.is_some() {
        records(options).await?;
    }
    if let Some(dir) = &options.media_dir {
        media::copy(dir, options.check_only).await?;
    }
    Ok(())
}

async fn records(options: &Options) -> Result<()> {
    let started = Instant::now();
    let from = options.from.as_deref().context("--from is required")?;
    let url = std::env::var("DATABASE_URL").context("DATABASE_URL is not set")?;
    let tables = tables::all();

    let source = Source::open(from)?;
    source.check_layout(&tables)?;
    let counts = source.check_rows(&tables)?;
    println!(
        "The old database: version {}, {} rows in {} tables, read and checked in {:.1} s",
        source.version,
        counts.iter().sum::<u64>(),
        tables.len(),
        started.elapsed().as_secs_f64()
    );
    running(&source, options)?;

    let mut conn = postgres::connect(&url).await?;
    postgres::check_layout(&mut conn, &tables).await?;
    let mut tx = postgres::begin(&mut conn, &tables, options.check_only).await?;
    let (mut rows, mut copied) = (0, 0);
    for (table, expected) in tables.iter().zip(counts) {
        let copying = Instant::now();
        let new = if options.check_only {
            0
        } else {
            postgres::copy(&mut tx, &source, table).await?
        };
        let copy_time = copying.elapsed().as_secs_f64();
        let comparing = Instant::now();
        let (count, checksum) = postgres::compare(&mut tx, &source, table).await?;
        if count != expected {
            bail!("{}: the counts differ", table.name);
        }
        if table.counted {
            let highest = source.highest_id(table)?;
            postgres::continue_ids(&mut tx, table, highest, options.check_only).await?;
        }
        let compared = format!(
            "compared in {:.2} s, checksum {checksum}",
            comparing.elapsed().as_secs_f64()
        );
        if options.check_only {
            println!("  {}: {count} rows are the same, {compared}", table.name);
        } else {
            println!(
                "  {}: {new} of {count} rows copied in {copy_time:.2} s{}, {compared}",
                table.name,
                speed(new, copy_time)
            );
        }
        rows += count;
        copied += new;
    }
    tx.commit().await.map_err(postgres::failed)?;
    let seconds = started.elapsed().as_secs_f64();
    if options.check_only {
        println!("Both databases hold the same {rows} rows. Checked in {seconds:.1} s");
    } else {
        println!(
            "Postgres holds the same {rows} rows as the old database, {copied} of them new, after {seconds:.1} s"
        );
    }
    Ok(())
}

fn speed(rows: u64, seconds: f64) -> String {
    if rows < 1000 || seconds <= 0.0 {
        return String::new();
    }
    format!(" ({:.0} a second)", rows as f64 / seconds)
}

/// A call cannot move while people are on it: their devices are connected to the old servers.
fn running(source: &Source, options: &Options) -> Result<()> {
    let running = source.running_calls()?;
    if running > 0 {
        if !options.running_calls {
            bail!(
                "{running} calls are not over, and a running call cannot move, so nothing was copied. \
                 Wait until they end, or restart the old ring-server once, which ends calls that \
                 were left open, and stop it again. --with-running-calls goes on anyway"
            );
        }
        println!(
            "{running} calls are not over. They are copied as they are, but nobody is on them in the \
             new place: the people are connected to the old servers. What was said until now is \
             kept. The new ring-server still has to end these calls, and their audio stays in the \
             old ring-media's folder (--media-dir copies it)"
        );
    }
    let unfinished = source.unfinished_audio()?;
    if unfinished > 0 {
        println!(
            "The audio of {unfinished} recordings or voicemails was not stored yet. If the old \
             ring-media does not finish it, it is in its folder (--media-dir copies it)"
        );
    }
    Ok(())
}
