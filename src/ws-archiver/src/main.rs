use anyhow::Context;
use chrono::NaiveDateTime;
use clap::Parser;
use glob::glob;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use tracing::{Level, info};
use zstd::{Decoder, Encoder};

use crate::partial_event::PartialEvent;

mod partial_event;

#[derive(Parser)]
struct Args {
    /// Directory holding raw event files output by ws-sse-cli for archiving
    #[arg(short, long, default_value = "./data")]
    data_dir: PathBuf,

    /// Base directory for the event archive
    #[arg(short, long, default_value = "./archive")]
    archive_dir: PathBuf,

    /// Don't delete the data files after splitting them into split files
    ///
    /// This flag has no effect on split files, which will always be deleted
    /// after being merged into an archive file.
    #[arg(short, long, default_value = "false")]
    keep: bool,

    /// The maximum number of data files to process in a single batch
    ///
    /// You must have enough free disk space to store a copy of all the files in a single batch.
    #[arg(short, long, default_value = "100")]
    max_files_to_process: usize,

    /// Don't process the N newest data files
    ///
    /// This is meant to prevent the archiver from attempting to archive files
    /// that may be actively in use by an instance of ws-sse-cli.
    ///
    /// File age is determined by the unix timestamp in the filename.
    #[arg(short, long, default_value = "3")]
    skip_newest: usize,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    tracing_subscriber::fmt()
        .with_max_level(Level::INFO)
        .with_writer(io::stderr)
        .init();

    // (File Path, Filename stem)
    let mut data_file_paths: Vec<(PathBuf, String)> = Vec::new();
    for data_file in args.data_dir.read_dir().with_context(|| {
        format!(
            "failed to read from data directory '{}'",
            args.data_dir.display()
        )
    })? {
        let data_file = data_file
            .context("failed to read file in data directory")?
            .path();
        let data_file_stem = data_file
            .file_stem()
            .with_context(|| {
                format!(
                    "failed to parse filename stem from path '{}'",
                    data_file.display()
                )
            })?
            .to_string_lossy()
            .to_string();

        if !data_file.to_string_lossy().ends_with(".jsonl") {
            continue;
        }

        data_file_paths.push((data_file, data_file_stem));
    }

    data_file_paths.sort();
    let files_to_archive = data_file_paths.len().saturating_sub(args.skip_newest);
    if files_to_archive == 0 {
        info!("no data files to archive");
        return Ok(());
    }

    info!("found {} data files to archive", files_to_archive);

    let mut start_idx = 0;
    while start_idx < data_file_paths.len() {
        let end_idx = match start_idx + args.max_files_to_process {
            x if x >= files_to_archive => files_to_archive,
            x => x,
        };

        let split_files = split_data_files(
            &data_file_paths[start_idx..end_idx],
            &args.archive_dir,
            args.keep,
        )?;
        archive_split_files(split_files)?;

        start_idx += args.max_files_to_process;
    }

    info!("checking for any remaining split files to process");

    let tempfile_pat_path = args
        .archive_dir
        .join("*") // year
        .join("*") // month
        .join("*") // day
        .join("*.split.jsonl");
    let tempfile_pat = tempfile_pat_path.to_string_lossy();

    let mut remaining_split_files: Vec<PathBuf> = Vec::new();
    for match_path in glob(&tempfile_pat)? {
        let match_path = match_path?;
        remaining_split_files.push(match_path);
    }

    if !remaining_split_files.is_empty() {
        info!(
            "found {} split files to process",
            remaining_split_files.len()
        );
        archive_split_files(remaining_split_files)?;
    }

    Ok(())
}

/// Process a set of data files into split files for archiving.
///
/// All data files passed will be processed. Make sure your free disk space is
/// at least as large as the total size of all data files to be processed.
fn split_data_files<P: AsRef<Path>>(
    data_files: &[(PathBuf, String)],
    archive_dir: P,
    keep: bool,
) -> anyhow::Result<Vec<PathBuf>> {
    let mut split_files: Vec<PathBuf> = Vec::new();

    for (data_file, data_file_stem) in data_files {
        info!("reading file '{}'", data_file.display());

        let chunks = read_to_chunks(data_file)?;
        for (key, mut chunk) in chunks {
            chunk.sort();
            chunk.dedup();

            let chunk_dir = archive_dir
                .as_ref()
                .join(format!("{}", key.format("%Y")))
                .join(format!("{}", key.format("%m")))
                .join(format!("{}", key.format("%d")));
            if !chunk_dir.exists() {
                fs::create_dir_all(&chunk_dir).with_context(|| {
                    format!("failed to create directory '{}'", chunk_dir.display())
                })?;
            }

            let chunk_path = chunk_dir.join(format!(
                "{}-{}.split.jsonl",
                key.format("%H"),
                data_file_stem
            ));

            {
                let mut chunk_file = File::create(&chunk_path).with_context(|| {
                    format!("failed to open file '{}' for writing", chunk_path.display())
                })?;
                for event in chunk {
                    event.write_line(&mut chunk_file).with_context(|| {
                        format!("failed to write to file '{}'", chunk_path.display())
                    })?;
                }
            }
            split_files.push(chunk_path);
        }

        if !keep {
            fs::remove_file(data_file)
                .with_context(|| format!("failed to remove file '{}'", data_file.display()))?;
        }
    }

    split_files.sort();
    Ok(split_files)
}

/// Process a set of split files for archiving into hourly archive files.
///
/// All split files passed will be archived and removed.
fn archive_split_files(split_files: Vec<PathBuf>) -> anyhow::Result<()> {
    // Map of hour file to files within that hour that need archiving
    let mut hours_to_archive: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    for path in split_files {
        // format: <hour>-events-12345.split.jsonl
        let path_stem = path
            .file_stem()
            .with_context(|| {
                format!(
                    "failed to get file stem for split file '{}'",
                    path.display()
                )
            })?
            .to_string_lossy();
        let (hour, _) = path_stem.split_once("-").with_context(|| {
            format!("failed to parse hour from split file '{}'", path.display())
        })?;
        let archive_path = path
            .parent()
            .with_context(|| format!("split file '{}' has no parent dir", path.display()))?
            .join(format!("{}.jsonl.zst", hour));

        hours_to_archive.entry(archive_path).or_default().push(path);
    }

    let mut hours_to_archive: Vec<(PathBuf, Vec<PathBuf>)> = hours_to_archive.into_iter().collect();
    hours_to_archive.sort();
    for (archive_file, split_files) in hours_to_archive {
        info!("updating archive {}", archive_file.display());

        let mut events: HashSet<PartialEvent> = HashSet::new();

        if archive_file.exists() {
            let fd = File::open(&archive_file)
                .with_context(|| format!("failed to open file '{}'", archive_file.display()))?;
            let decoder = Decoder::new(fd)?;
            let bufr = BufReader::new(decoder);
            for (idx, line) in bufr.lines().enumerate() {
                let line = line.with_context(|| {
                    format!(
                        "failed reading decompressed line {} of '{}'",
                        idx + 1,
                        archive_file.display()
                    )
                })?;
                if line.is_empty() {
                    continue;
                }

                let event = PartialEvent::try_from(line.as_str()).with_context(|| {
                    format!(
                        "error parsing decompressed line {} of '{}'",
                        idx + 1,
                        archive_file.display()
                    )
                })?;
                events.insert(event);
            }
        }

        for split_file in &split_files {
            let bufr = BufReader::new(
                File::open(split_file)
                    .with_context(|| format!("failed to open file '{}'", split_file.display()))?,
            );
            for (idx, line) in bufr.lines().enumerate() {
                let line = line.with_context(|| {
                    format!(
                        "failed reading decompressed line {} of '{}'",
                        idx + 1,
                        archive_file.display()
                    )
                })?;
                if line.is_empty() {
                    continue;
                }

                let event = PartialEvent::try_from(line.as_str()).with_context(|| {
                    format!(
                        "error parsing decompressed line {} of '{}'",
                        idx + 1,
                        archive_file.display()
                    )
                })?;
                events.insert(event);
            }
        }

        let mut events: Vec<PartialEvent> = events.into_iter().collect();
        events.sort();
        events.dedup();

        // Create file in separate path and then rename it
        let archive_tmppath = archive_file
            .parent()
            .unwrap()
            .join(format!(".{}", archive_file.file_name().unwrap().display()));
        let ofd = File::create(&archive_tmppath).with_context(|| {
            format!("failed to open '{}' for writing", archive_tmppath.display())
        })?;
        let mut encoder = Encoder::new(ofd, 0)?;
        for event in events {
            event
                .write_line(&mut encoder)
                .with_context(|| format!("failed to write to '{}'", archive_tmppath.display()))?;
        }
        encoder.finish()?;
        fs::rename(&archive_tmppath, &archive_file).with_context(|| {
            format!(
                "failed to rename temp archive file to '{}'",
                archive_file.display()
            )
        })?;

        // Clean up split files
        for split_file in split_files {
            fs::remove_file(&split_file).with_context(|| {
                format!(
                    "failed to remove split file '{}' after archiving",
                    split_file.display()
                )
            })?;
        }
    }

    Ok(())
}

fn read_to_chunks<P: AsRef<Path>>(
    file_path: P,
) -> anyhow::Result<HashMap<NaiveDateTime, Vec<PartialEvent>>> {
    let fd = File::open(&file_path).with_context(|| {
        format!(
            "failed to open '{}' for reading",
            file_path.as_ref().display()
        )
    })?;
    let bufr = BufReader::new(fd);

    let mut date_chunks: HashMap<NaiveDateTime, Vec<PartialEvent>> = HashMap::new();

    for (idx, line) in bufr.lines().enumerate() {
        let line = line.with_context(|| {
            format!(
                "failed reading line {} of '{}'",
                idx + 1,
                file_path.as_ref().display()
            )
        })?;
        if line.is_empty() {
            continue;
        }

        let event = PartialEvent::try_from(line.as_str()).with_context(|| {
            format!(
                "error parsing line {} of '{}'",
                idx + 1,
                file_path.as_ref().display(),
            )
        })?;
        let key = event
            .hour()
            .context("failed to convert timestamp to hour precision")?;

        date_chunks.entry(key).or_default().push(event);
    }

    Ok(date_chunks)
}
