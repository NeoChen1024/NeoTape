//! `neotape-dump`: copy every physical record from tape into numbered spool files.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use clap::{ArgAction, Parser};
use neotape_cli::{
    CliError, CliProgressMode, CliShell, EXIT_OK, format_media_error_with_hint,
    handle_completions_if_requested, run_cli,
};
use neotape_media::spool::spool_final_path;
use neotape_media::tape::{MediaSource, RecordEvent, RecordReader};
use neotape_session::progress::{
    PeriodicProgress, ProgressRenderMode, RateSampler, TransferCounters, count_rate,
    format_total_and_timing, humanize_bytes, resolve_progress_mode, write_diagnostic,
    write_progress_rendered,
};

#[derive(Debug, Parser)]
#[command(
    name = "neotape-dump",
    version,
    about = "Copy raw physical tape records into numbered spool files preserving filemarks",
    after_help = "Examples:\n  neotape-dump --tape /dev/nst0 --spool ./vol1-dump -v"
)]
struct Cli {
    /// Linux tape device path (for example /dev/nst0).
    #[arg(long, value_name = "DEV", required = true, help_heading = "Media Options")]
    tape: PathBuf,

    /// Destination empty spool directory path.
    #[arg(long, value_name = "DIR", required = true, help_heading = "Media Options")]
    spool: PathBuf,

    /// Verbose diagnostics on stderr (`-v` per completed file, `-vv` per physical record).
    #[arg(short = 'v', long, action = ArgAction::Count, help_heading = "Output & Diagnostics")]
    verbose: u8,

    /// Periodic 1-second progress display mode.
    #[arg(
        long,
        value_enum,
        default_value_t = CliProgressMode::Auto,
        help_heading = "Output & Diagnostics"
    )]
    progress: CliProgressMode,

    /// Print shell completion script (`bash`, `zsh`, or `fish`) to stdout and exit.
    #[arg(long, value_enum, value_name = "SHELL", help_heading = "Output & Diagnostics")]
    completions: Option<CliShell>,
}

fn prepare_empty_target(target: &Path) -> Result<(), CliError> {
    if target.exists() && !target.is_dir() {
        return Err(CliError::runtime(format!(
            "target is not a directory: {}",
            target.display()
        )));
    }
    fs::create_dir_all(target)
        .map_err(|e| CliError::runtime(format!("create {}: {e}", target.display())))?;
    let mut entries = fs::read_dir(target)
        .map_err(|e| CliError::runtime(format!("read directory {}: {e}", target.display())))?;
    if entries.next().is_some() {
        return Err(CliError::runtime(format!(
            "target directory is not empty: {}",
            target.display()
        )));
    }
    Ok(())
}

fn start_dump_progress(
    counters: Arc<TransferCounters>,
    render_mode: ProgressRenderMode,
) -> Option<PeriodicProgress> {
    let mut sampler = RateSampler::new();
    PeriodicProgress::start_if_enabled(render_mode, move || {
        let input = counters.input_bytes.load(Ordering::Relaxed);
        let output = counters.output_bytes.load(Ordering::Relaxed);
        let records = counters.items.load(Ordering::Relaxed);
        let file_num = counters.slice.load(Ordering::Relaxed);
        let rates = sampler.sample(input, output, records);
        let timing = format_total_and_timing(output, None, sampler.elapsed());
        write_progress_rendered(
            render_mode,
            &format!(
                "in {:>5}/s out {:>5}/s | {timing} | file {file_num} {}/s",
                humanize_bytes(rates.input_bps),
                humanize_bytes(rates.output_bps),
                count_rate(rates.items_per_sec),
            ),
        );
    })
}

fn dump_reader_to_spool(
    reader: &mut RecordReader,
    target: &Path,
    verbose: u8,
    counters: Option<&TransferCounters>,
) -> Result<(u64, u64, u64), CliError> {
    let mut file_num = 0u64;
    let mut tape_files = 0u64;
    let mut records = 0u64;
    let mut bytes = 0u64;

    let mut current_path = spool_final_path(target, file_num);
    let mut output = File::create(&current_path)
        .map_err(|e| CliError::runtime(format!("open {}: {e}", current_path.display())))?;
    let mut current_file_bytes = 0u64;

    loop {
        match reader
            .next_record()
            .map_err(|e| CliError::runtime(format_media_error_with_hint(&e, true)))?
        {
            RecordEvent::Record { data, .. } => {
                let n = u64::try_from(data.len()).expect("usize fits in u64");
                if let Some(c) = counters {
                    c.input_bytes.fetch_add(n, Ordering::Relaxed);
                }
                output.write_all(&data).map_err(|e| {
                    CliError::runtime(format!("write {}: {e}", current_path.display()))
                })?;
                if let Some(c) = counters {
                    c.output_bytes.fetch_add(n, Ordering::Relaxed);
                    c.items.fetch_add(1, Ordering::Relaxed);
                    c.slice.store(file_num, Ordering::Relaxed);
                }
                records += 1;
                bytes += n;
                current_file_bytes += n;
                if verbose >= 2 {
                    write_diagnostic(&format!(
                        "neotape-dump: record #{records} file={file_num} bytes={n}"
                    ));
                }
            }
            RecordEvent::Filemark { .. } => {
                output.flush().map_err(|e| {
                    CliError::runtime(format!("flush {}: {e}", current_path.display()))
                })?;
                drop(output);
                tape_files += 1;
                if verbose >= 1 {
                    write_diagnostic(&format!("neotape-dump: wrote {}", current_path.display()));
                }
                file_num += 1;
                current_path = spool_final_path(target, file_num);
                output = File::create(&current_path).map_err(|e| {
                    CliError::runtime(format!("open {}: {e}", current_path.display()))
                })?;
                current_file_bytes = 0;
            }
            RecordEvent::End => {
                output.flush().map_err(|e| {
                    CliError::runtime(format!("flush {}: {e}", current_path.display()))
                })?;
                drop(output);
                if current_file_bytes == 0 {
                    let _ = fs::remove_file(&current_path);
                } else {
                    tape_files += 1;
                    if verbose >= 1 {
                        write_diagnostic(&format!("neotape-dump: wrote {}", current_path.display()));
                    }
                }
                break;
            }
        }
    }
    Ok((records, bytes, tape_files))
}

fn run(cli: Cli) -> Result<u8, CliError> {
    let _ = cli.completions;
    prepare_empty_target(&cli.spool)?;
    let mut reader = RecordReader::open(&MediaSource::Tape(cli.tape))
        .map_err(|e| CliError::runtime(format_media_error_with_hint(&e, true)))?;
    let counters = Arc::new(TransferCounters::default());
    let render_mode = resolve_progress_mode(cli.progress.into(), false);
    let mut progress = start_dump_progress(Arc::clone(&counters), render_mode);
    let (records, bytes, tape_files) =
        dump_reader_to_spool(&mut reader, &cli.spool, cli.verbose, Some(&counters))?;
    if let Some(ref mut p) = progress {
        p.stop();
    }
    write_diagnostic(&format!(
        "neotape-dump: dump complete: records={records} bytes={bytes} tape_files={tape_files}"
    ));
    Ok(EXIT_OK)
}

fn main() -> ExitCode {
    if let Some(code) = handle_completions_if_requested::<Cli>("neotape-dump") {
        return code;
    }
    let cli = Cli::parse();
    run_cli("neotape-dump", || run(cli))
}

#[cfg(test)]
mod tests {
    use super::*;
    use neotape_media::ioctl::{GMT_ONLINE, TapeStatus};
    use neotape_media::tape::{MediaDevice, MediaError};
    use std::collections::VecDeque;
    use tempfile::TempDir;

    #[derive(Debug)]
    struct MockDumpTape {
        events: VecDeque<RecordEvent>,
    }

    impl MediaDevice for MockDumpTape {
        fn device_label(&self) -> &'static str {
            "mock-tape"
        }
        fn read_record(&mut self) -> Result<RecordEvent, MediaError> {
            Ok(self.events.pop_front().unwrap_or(RecordEvent::End))
        }
        fn write_record(&mut self, _data: &[u8]) -> Result<(), MediaError> {
            Ok(())
        }
        fn write_filemark(&mut self, _count: i32) -> Result<(), MediaError> {
            Ok(())
        }
        fn rewind(&mut self) -> Result<(), MediaError> {
            Ok(())
        }
        fn space_to_eod(&mut self) -> Result<(), MediaError> {
            Ok(())
        }
        fn space_fwd_filemarks(&mut self, _count: i32) -> Result<(), MediaError> {
            Ok(())
        }
        fn space_back_filemarks(&mut self, _count: i32) -> Result<(), MediaError> {
            Ok(())
        }
        fn space_fwd_records(&mut self, _count: i32) -> Result<(), MediaError> {
            Ok(())
        }
        fn space_back_records(&mut self, _count: i32) -> Result<(), MediaError> {
            Ok(())
        }
        fn set_variable_block_mode(&mut self) -> Result<(), MediaError> {
            Ok(())
        }
        fn status(&self) -> Result<TapeStatus, MediaError> {
            Ok(TapeStatus {
                gstat: GMT_ONLINE,
                ..TapeStatus::default()
            })
        }
    }

    #[test]
    fn dump_preserves_raw_records_and_filemarks_without_parsing() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("out");
        prepare_empty_target(&target).unwrap();

        let mock = MockDumpTape {
            events: VecDeque::from([
                RecordEvent::Record {
                    data: b"RAW-BOT-TAR-BLOCK".to_vec(),
                    file_num: 0,
                    source_name: "mock".to_owned(),
                },
                RecordEvent::Filemark {
                    file_num: 0,
                    source_name: "mock".to_owned(),
                },
                RecordEvent::Record {
                    data: b"REC-A".to_vec(),
                    file_num: 1,
                    source_name: "mock".to_owned(),
                },
                RecordEvent::Record {
                    data: b"REC-B".to_vec(),
                    file_num: 1,
                    source_name: "mock".to_owned(),
                },
                RecordEvent::Filemark {
                    file_num: 1,
                    source_name: "mock".to_owned(),
                },
                RecordEvent::End,
            ]),
        };
        let mut reader = RecordReader::from_device(Box::new(mock));
        let (records, bytes, tape_files) =
            dump_reader_to_spool(&mut reader, &target, 0, None).unwrap();
        assert_eq!(records, 3);
        assert_eq!(bytes, 17 + 5 + 5);
        assert_eq!(tape_files, 2);
        assert_eq!(
            fs::read(target.join("NT000000.NTS")).unwrap(),
            b"RAW-BOT-TAR-BLOCK"
        );
        assert_eq!(fs::read(target.join("NT000001.NTS")).unwrap(), b"REC-AREC-B");
        assert!(!target.join("NT000002.NTS").exists());

        // Non-empty target must be rejected.
        assert!(prepare_empty_target(&target).is_err());
    }
}
