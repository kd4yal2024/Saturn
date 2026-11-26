//! Optional local export of historical IQ for offline decoding. The listener
//! has no radio controls and never holds a continuity slot while performing I/O.

use std::io::{self, BufWriter, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::rx_continuity::{Frame, History, ReplayError};

const SOCKET_ENV: &str = "SATURN_RX_IQ_REPLAY_SOCKET";
const IO_TIMEOUT: Duration = Duration::from_millis(100);
const REQUEST_BUDGET: Duration = Duration::from_secs(2);

pub(crate) struct Recorder {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    path: PathBuf,
    identity: (u64, u64),
}

impl Recorder {
    pub(crate) fn optional(history: Arc<History>) -> io::Result<Option<Self>> {
        std::env::var_os(SOCKET_ENV)
            .map(|path| Self::bind(PathBuf::from(path), history))
            .transpose()
    }

    fn bind(path: PathBuf, history: Arc<History>) -> io::Result<Self> {
        require_private_parent(&path)?;
        let listener = UnixListener::bind(&path)?;
        let metadata = std::fs::symlink_metadata(&path)?;
        let stop = Arc::new(AtomicBool::new(false));
        let mut recorder = Self {
            stop,
            worker: None,
            path,
            identity: (metadata.dev(), metadata.ino()),
        };
        std::fs::set_permissions(&recorder.path, std::fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let worker_stop = recorder.stop.clone();
        recorder.worker = Some(
            thread::Builder::new()
                .name("saturn-rx-replay".into())
                .spawn(move || {
                    while !worker_stop.load(Ordering::Acquire) {
                        match listener.accept() {
                            Ok((socket, _)) => {
                                // A failed or incomplete export has no commit footer.
                                let _ = serve(socket, &history, &worker_stop);
                            }
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                                thread::park_timeout(Duration::from_millis(20));
                            }
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                            Err(error) => {
                                eprintln!("saturn-bridge: IQ replay listener stopped: {error}");
                                break;
                            }
                        }
                    }
                })?,
        );
        Ok(recorder)
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
        if std::fs::symlink_metadata(&self.path)
            .is_ok_and(|meta| (meta.dev(), meta.ino()) == self.identity)
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn require_private_parent(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|_| path.is_absolute())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "IQ replay socket needs an absolute path",
            )
        })?;
    let meta = std::fs::symlink_metadata(parent)?;
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "IQ replay socket needs a private parent directory owned by the Bridge uid",
        ));
    }
    Ok(())
}

fn serve(mut socket: UnixStream, history: &History, stop: &AtomicBool) -> io::Result<()> {
    socket.set_read_timeout(Some(IO_TIMEOUT))?;
    socket.set_write_timeout(Some(IO_TIMEOUT))?;
    let deadline = Instant::now() + REQUEST_BUDGET;
    let mut request = [0; 96];
    let mut length = 0;
    loop {
        if stop.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        let read = socket.read(&mut request[length..])?;
        if read == 0 {
            break;
        }
        length += read;
        if request[..length].contains(&b'\n') || length == request.len() {
            break;
        }
    }
    let request = std::str::from_utf8(&request[..length])
        .ok()
        .and_then(|text| text.strip_suffix('\n'))
        .unwrap_or_default();
    let mut words = request.split_ascii_whitespace();
    let mut output = BufWriter::with_capacity(crate::rx_continuity::REPLAY_IO_BUFFER_BYTES, socket);
    match (words.next(), words.next(), words.next(), words.next()) {
        (Some("BOUNDS"), None, None, None) => {
            if let Some(bounds) = history.retained_bounds() {
                writeln!(output, "BOUNDS {} {}", bounds.start, bounds.end)?;
            } else {
                writeln!(output, "EMPTY")?;
            }
        }
        (Some("READ"), Some(first), Some(end), None) => {
            let first = first.parse().map_err(io::Error::other)?;
            let end = end.parse().map_err(io::Error::other)?;
            let mut write_error = None;
            let replay = history.replay(first..end, |frame, iq| {
                if write_error.is_some() {
                    return;
                }
                if stop.load(Ordering::Acquire) || Instant::now() >= deadline {
                    write_error = Some(io::Error::from(io::ErrorKind::TimedOut));
                    return;
                }
                write_error = write_frame(&mut output, history, frame, iq).err();
            });
            if let Some(error) = write_error {
                return Err(error);
            }
            match replay {
                Ok(()) => writeln!(output, "DONE {first} {end}")?,
                Err(ReplayError::Busy) => writeln!(output, "ERROR busy")?,
                Err(ReplayError::InvalidRange) => writeln!(output, "ERROR range")?,
                Err(ReplayError::Unavailable {
                    first_pair,
                    end_pair,
                }) => {
                    writeln!(output, "ERROR unavailable {first_pair} {end_pair}")?;
                }
            }
        }
        _ => writeln!(output, "ERROR request")?,
    }
    output.flush()
}

fn write_frame(
    output: &mut impl Write,
    history: &History,
    frame: Frame,
    iq: &[f32],
) -> io::Result<()> {
    let input = frame.input;
    let stream = input.stream;
    let (source_first, source_last) = match input.source {
        crate::rx_continuity::Source::P2 { first, last } => (u64::from(first), u64::from(last)),
        crate::rx_continuity::Source::Dma {
            first_read,
            last_read,
        } => (first_read, last_read),
    };
    let (gap, missing_packets) = match input.gap {
        Some(crate::rx_continuity::Gap::P2MissingPackets(count)) => ("p2_packets", count),
        Some(crate::rx_continuity::Gap::P2SequenceReset) => ("p2_reset", 0),
        Some(crate::rx_continuity::Gap::DmaDiscontinuity) => ("dma_discontinuity", 0),
        None => ("none", 0),
    };
    // An observation can precede ring construction on the first P2 datagram.
    let observed_us = input
        .observed
        .checked_duration_since(history.origin)
        .map_or_else(
            || -(history.origin.duration_since(input.observed).as_micros() as i128),
            |elapsed| elapsed.as_micros() as i128,
        );
    writeln!(
        output,
        "IQ {} {} {:?} {} {} {} {} {} {:?} {} {} {:?} {} {} {} {}",
        frame.first_pair,
        frame.pairs,
        stream.backend,
        stream.receiver,
        stream.generation,
        stream.epoch,
        stream.rate_hz,
        stream.center_hz,
        stream.epoch_evidence,
        source_first,
        source_last,
        input.clock,
        observed_us,
        u8::from(input.boundary),
        gap,
        missing_packets
    )?;
    for sample in iq {
        output.write_all(&sample.to_bits().to_le_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RadioBackend;
    use crate::rx_continuity::{ClockStage, EpochEvidence, Input, Publisher, Source, Stream};
    use std::io::{BufRead, BufReader};

    #[test]
    fn local_export_commits_exact_payload_and_disambiguates_metadata() {
        let mut publisher = Publisher::new().unwrap();
        let values = [-0.0, f32::from_bits(0x7fc0_1234), 0.3, -0.22];
        publisher.push(
            Input {
                stream: Stream {
                    backend: RadioBackend::P2,
                    receiver: 2,
                    generation: 1,
                    epoch: 1,
                    rate_hz: 384_000,
                    center_hz: 7_200_000,
                    epoch_evidence: EpochEvidence::P2HostCommand,
                },
                source: Source::P2 {
                    first: 12,
                    last: 12,
                },
                observed: Instant::now(),
                clock: ClockStage::P2SocketReceive,
                boundary: true,
                gap: None,
            },
            &values,
        );
        publisher.flush();
        let (mut client, server) = UnixStream::pair().unwrap();
        client.write_all(b"READ 0 2\n").unwrap();
        serve(server, &publisher.history, &AtomicBool::new(false)).unwrap();
        let mut reader = BufReader::new(client);
        let mut header = String::new();
        reader.read_line(&mut header).unwrap();
        assert!(header
            .starts_with("IQ 0 2 P2 2 1 1 384000 7200000 P2HostCommand 12 12 P2SocketReceive"));
        let mut bytes = [0; 16];
        reader.read_exact(&mut bytes).unwrap();
        assert_eq!(
            bytes.as_slice(),
            values
                .into_iter()
                .flat_map(|x| x.to_bits().to_le_bytes())
                .collect::<Vec<_>>()
        );
        let mut footer = String::new();
        reader.read_line(&mut footer).unwrap();
        assert_eq!(footer, "DONE 0 2\n");
    }
}
