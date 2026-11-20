//! FreeDV controls on the managed operator lane.
use super::*;
use crate::tx_thread::freedv;

pub(in crate::tx_thread) struct FreeDvArm {
    pub(in crate::tx_thread) encoder: Option<freedv::Encoder>,
    pub(in crate::tx_thread) requested_at: Instant,
    client: u64,
    id: u64,
    operator: Arc<OperatorIngress>,
    cancel: Cancel,
    pending: Arc<AtomicBool>,
    answered: bool,
}

impl FreeDvArm {
    pub(in crate::tx_thread) fn answer(&mut self, status: &str) {
        self.answered = true;
        self.operator.settings_reply(
            self.client,
            format!("saturn_freedv:tx,{},{};", self.id, status),
            || self.cancel.release(),
        );
    }
}

impl Drop for FreeDvArm {
    fn drop(&mut self) {
        if !self.answered {
            self.answer("rejected,CleanupPending");
        }
        self.pending.store(false, Ordering::Release);
    }
}

fn passband(mode: DemodMode, low: i32, high: i32) -> bool {
    matches!(mode, DemodMode::Usb | DemodMode::DigU) && low <= 600 && high >= 2400
}

impl SharedIngress {
    pub(crate) fn freedv_rx_context(&self, state: &crate::radio_model::DesiredRadioState) {
        self.freedv_receive.compatible(passband(
            state.mode,
            state.filter_low_hz,
            state.filter_high_hz,
        ));
    }

    pub(crate) fn freedv_rx_reset(&self) {
        self.freedv_receive.reset();
    }

    pub(crate) fn freedv_rx_audio(
        &self,
        rate: u32,
        raw: &[f32],
        decoded: &mut [f32],
    ) -> Option<u64> {
        self.freedv_receive.audio(rate, raw, decoded)
    }

    pub(crate) fn freedv_listening(&self) -> bool {
        self.freedv_receive.listening()
    }

    pub(crate) fn freedv_disconnect(&self, client: u64) {
        self.freedv_receive.stop(client);
    }

    pub(crate) fn freedv_message(
        &self,
        client: u64,
        text: &str,
        capture: Option<&Capture>,
    ) -> bool {
        let mut commands = text.split(';').map(str::trim).filter(|c| !c.is_empty());
        let Some(command) = commands
            .next()
            .and_then(|c| c.strip_prefix("saturn_freedv:"))
        else {
            return false;
        };
        let mut batched = false;
        for extra in commands {
            if extra == "trx:0,false" {
                self.release();
                return true;
            }
            batched = true;
        }
        if self.operator.settings_permission(client).is_err() {
            return true;
        }
        let reply = |message: &str| {
            self.operator
                .status_reply(format!("saturn_freedv:{message};"));
        };
        if batched {
            reply("error,InvalidConfig");
            return true;
        }

        match command {
            "caps" => {
                reply(if freedv::available() {
                    "caps,700D"
                } else {
                    "caps,unavailable"
                });
            }
            "listen" => {
                let context = capture.is_some_and(|c| {
                    let d = &c.model.desired;
                    passband(d.mode, d.filter_low_hz, d.filter_high_hz)
                });
                if !context {
                    reply("error,RxPassband");
                } else if !freedv::available() {
                    reply("error,NativeUnverified");
                } else {
                    crate::tci::RxOpusTransport::prepare_freedv();
                    if self.freedv_receive.listen(client) {
                        reply("rx,searching");
                    } else {
                        reply("error,NativeFailure");
                    }
                }
            }
            "rxstop" => {
                self.freedv_receive.stop(client);
                reply("rx,stopped");
            }
            "status" => match self.freedv_receive.status(client) {
                Some((true, snr)) if snr.is_finite() => reply(&format!("rx,sync,{snr:.1}")),
                Some(_) => reply("rx,searching"),
                None => reply("rx,stopped"),
            },
            _ => {
                if let Some(id) = command
                    .strip_prefix("tx,")
                    .and_then(|raw| raw.parse::<u64>().ok())
                    .filter(|id| *id != 0)
                {
                    if let Err(fault) = self.start_freedv(client, id, capture) {
                        self.operator.settings_reply(
                            client,
                            format!("saturn_freedv:tx,{id},rejected,{fault:?};"),
                            || self.release(),
                        );
                    }
                } else {
                    reply("error,InvalidConfig");
                }
            }
        }
        true
    }

    fn start_freedv(&self, client: u64, id: u64, capture: Option<&Capture>) -> Result<(), Fault> {
        let c = capture
            .filter(|c| c.phase == Phase::ReadyOff && c.stamp.output.is_none())
            .ok_or(Fault::CleanupPending)?;
        let d = &c.model.desired;
        if self.generated_trials_only()
            || c.measurement_only
            || c.source != TxAudioSource::Tci
            || !self.remote_media_review()
            || d.two_tone_enabled
            || !passband(d.mode, d.tx_filter_low_hz, d.tx_filter_high_hz)
        {
            return Err(Fault::InvalidConfig);
        }
        if !freedv::available() {
            return Err(Fault::NativeUnverified);
        }
        let credential = self.operator.receive(
            client,
            "trx:0,true",
            c.stamp.release,
            c.stamp.fence,
            c.stamp.revision,
        )?;
        self.freedv_pending
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| Fault::CleanupPending)?;
        let Some(encoder) = freedv::Encoder::start() else {
            self.freedv_pending.store(false, Ordering::Release);
            return Err(Fault::NativeFailure);
        };
        let mut arm = AuthorizedArm::new(credential);
        arm.freedv = Some(FreeDvArm {
            encoder: Some(encoder),
            requested_at: c.received_at,
            client,
            id,
            operator: self.operator.clone(),
            cancel: self.cancel.clone(),
            pending: self.freedv_pending.clone(),
            answered: false,
        });
        // A failed queue submission drops the arm and sends its terminal reply.
        let _ = self.send_command(TxCommand::PureSignalAuthorizedArm(arm));
        Ok(())
    }
}
