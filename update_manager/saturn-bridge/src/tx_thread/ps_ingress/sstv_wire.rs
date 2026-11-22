//! SSTV dispatch on the managed operator control lane.
use super::*;
use crate::tx_thread::sstv;

impl SharedIngress {
    pub(crate) fn sstv_audio(&self, rate: u32, stereo: &[f32]) {
        self.sstv.audio(rate, stereo);
    }

    pub(crate) fn sstv_reset_audio(&self) {
        self.sstv.reset_audio();
    }

    pub(crate) fn sstv_disconnect(&self, client: u64) {
        self.sstv.disconnect(client);
    }

    // Control-lane upload is staged and encoded before a separate, explicit
    // TX action. Only the current operator can read, write, or arm this job.
    pub(crate) fn sstv_message(&self, client: u64, text: &str, capture: Option<&Capture>) -> bool {
        use base64::{engine::general_purpose::STANDARD, Engine};
        use sstv::{IMAGE_BYTES, RATE, TRANSFER_BYTES};

        let mut commands = text
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .peekable();
        if !commands
            .peek()
            .is_some_and(|s| s.starts_with("saturn_sstv:"))
        {
            return false;
        }
        let command = commands.next().unwrap().trim_start_matches("saturn_sstv:");
        let reply = |value: &str| {
            self.operator
                .settings_reply(client, format!("saturn_sstv:{value};"), || {})
        };
        if let Err(fault) = self.operator.settings_permission(client) {
            if let Some(id) = command
                .strip_prefix("tx,")
                .and_then(|request| request.split_once(','))
                .and_then(|(_, id)| id.parse::<u64>().ok())
                .filter(|&id| id != 0)
            {
                reply(&format!("tx,{id},rejected,{fault:?}"));
            }
            return true;
        }
        let verb = match command.split(',').next().unwrap_or("") {
            verb @ ("caps" | "listen" | "rxstop" | "status" | "read" | "upload" | "prepared"
            | "tx") => verb,
            _ => "unknown",
        };
        let mut batched = false;
        for extra in commands {
            if extra == "trx:0,false" {
                self.release();
                return true;
            }
            batched = true;
        }
        let error = |fault: Fault| format!("error,{verb},{fault:?}");
        let response = (|| -> Result<Option<String>, Fault> {
            if batched {
                return Err(Fault::InvalidConfig);
            }
            let args: Vec<_> = command.splitn(5, ',').collect();
            let number = |raw: &str| raw.parse::<u64>().map_err(|_| Fault::InvalidConfig);
            match args.as_slice() {
                ["caps"] => Ok(Some("caps,robot36-v1".into())),
                ["listen"] => {
                    self.sstv.listen(client).map_err(|_| Fault::NativeFailure)?;
                    Ok(Some("rx,listening".into()))
                }
                ["rxstop"] => {
                    self.sstv.stop_receive(client);
                    Ok(Some("rx,stopped".into()))
                }
                ["status"] => Ok(self.sstv.state(client).map(|s| format!("rx,{s}"))),
                ["read", serial, offset] => {
                    let serial = number(serial)?;
                    let offset =
                        usize::try_from(number(offset)?).map_err(|_| Fault::InvalidConfig)?;
                    let data = self.sstv.read(client, serial, offset).ok_or(Fault::Stale)?;
                    Ok(Some(format!("pixels,{serial},{offset},{data}")))
                }
                ["upload", id, offset, data] => {
                    let c = capture
                        .filter(|c| c.phase == Phase::ReadyOff)
                        .ok_or(Fault::CleanupPending)?;
                    if c.stamp.output.is_some()
                        || self.cancel.output_open()
                        || self.sstv_pending.load(Ordering::Acquire)
                        || data.len() > TRANSFER_BYTES.div_ceil(3) * 4
                    {
                        return Err(Fault::InvalidConfig);
                    }
                    let id = number(id)?;
                    let offset =
                        usize::try_from(number(offset)?).map_err(|_| Fault::InvalidConfig)?;
                    let bytes = STANDARD.decode(data).map_err(|_| Fault::InvalidConfig)?;
                    if id == 0
                        || offset >= IMAGE_BYTES
                        || bytes.len() != TRANSFER_BYTES.min(IMAGE_BYTES - offset)
                    {
                        return Err(Fault::InvalidConfig);
                    }
                    let mut upload = self.sstv.upload.lock_unpoisoned();
                    if upload.busy {
                        return Err(Fault::CleanupPending);
                    }
                    if offset == 0 {
                        *upload = sstv::Upload {
                            client,
                            id,
                            rgb: Vec::with_capacity(IMAGE_BYTES),
                            ..Default::default()
                        };
                    }
                    if upload.client != client || upload.id != id || offset != upload.rgb.len() {
                        return Err(Fault::Stale);
                    }
                    upload.rgb.extend_from_slice(&bytes);
                    let total = upload.rgb.len();
                    if total == IMAGE_BYTES {
                        let rgb = std::mem::take(&mut upload.rgb);
                        upload.busy = true;
                        if self.sstv.prepare(client, id, rgb).is_err() {
                            upload.busy = false;
                            upload.failed = true;
                            return Err(Fault::NativeFailure);
                        }
                    }
                    Ok(Some(format!("upload,{id},{total}")))
                }
                ["prepared", id] => {
                    let id = number(id)?;
                    let upload = self.sstv.upload.lock_unpoisoned();
                    if upload.client != client || upload.id != id {
                        return Err(Fault::Stale);
                    }
                    if upload.failed {
                        return Err(Fault::NativeFailure);
                    }
                    if let Some(wave) = &upload.waveform {
                        Ok(Some(format!(
                            "prepared,{id},{}",
                            wave.len() * 1000 / RATE as usize
                        )))
                    } else {
                        Ok(Some(format!("preparing,{id}")))
                    }
                }
                ["tx", upload, id] => {
                    let id = number(id)?;
                    match self.start_sstv(client, number(upload)?, id, capture) {
                        Ok(()) => Ok(None),
                        Err(fault) => Ok(Some(format!("tx,{id},rejected,{fault:?}"))),
                    }
                }
                _ => Err(Fault::InvalidConfig),
            }
        })();
        match response {
            Ok(Some(value)) => {
                reply(&value);
            }
            Err(fault) => {
                reply(&error(fault));
            }
            Ok(None) => {}
        }
        true
    }

    fn start_sstv(
        &self,
        client: u64,
        upload_id: u64,
        id: u64,
        capture: Option<&Capture>,
    ) -> Result<(), Fault> {
        let c = capture
            .filter(|c| c.phase == Phase::ReadyOff && c.stamp.output.is_none())
            .ok_or(Fault::CleanupPending)?;
        let desired = &c.model.desired;
        if self.generated_trials_only()
            || c.measurement_only
            || c.source != TxAudioSource::Tci
            || !matches!(desired.mode, DemodMode::Usb | DemodMode::DigU)
            || desired.tx_filter_low_hz > 1100
            || desired.tx_filter_high_hz < 2300
            || desired.two_tone_enabled
        {
            return Err(Fault::InvalidConfig);
        }
        let waveform = {
            let mut upload = self.sstv.upload.lock_unpoisoned();
            if upload.client != client || upload.id != upload_id || id <= upload.last_send_id {
                return Err(Fault::Stale);
            }
            let waveform = upload.waveform.clone().ok_or(Fault::CleanupPending)?;
            upload.last_send_id = id;
            waveform
        };
        let credential = self.operator.receive(
            client,
            "trx:0,true",
            c.stamp.release,
            c.stamp.fence,
            c.stamp.revision,
        )?;
        self.sstv_pending
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| Fault::CleanupPending)?;
        let ticket = SstvTrial {
            playback: sstv::Playback::new(waveform),
            requested_at: c.received_at,
            client,
            id,
            operator: self.operator.clone(),
            cancel: self.cancel.clone(),
            pending: self.sstv_pending.clone(),
            terminal: false,
        };
        if !ticket.reply("queued") {
            return Err(Fault::TxAuthority);
        }
        let mut arm = AuthorizedArm::new(credential);
        arm.sstv = Some(ticket);
        self.send_command(TxCommand::PureSignalAuthorizedArm(arm))
    }
}
