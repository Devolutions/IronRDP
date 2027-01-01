use std::sync::{Arc, Mutex};

use ironrdp_core::encode_vec;
use ironrdp_dvc::DvcProcessor as _;
use ironrdp_rdpsnd::pdu::{
    AudioFormat, AudioFormatFlags, ClientAudioFormatPdu, ClientAudioOutputPdu, QualityMode, QualityModePdu,
    TrainingConfirmPdu, Version, WaveFormat,
};
use ironrdp_rdpsnd::server::{NegotiatedFormat, RdpsndError, RdpsndServer, RdpsndServerHandler, negotiate_formats};
use tracing_subscriber::layer::SubscriberExt as _;

const CHANNEL_ID: u32 = 7;

fn pcm(samples_per_sec: u32) -> AudioFormat {
    AudioFormat {
        format: WaveFormat::PCM,
        n_channels: 2,
        n_samples_per_sec: samples_per_sec,
        n_avg_bytes_per_sec: samples_per_sec * 4,
        n_block_align: 4,
        bits_per_sample: 16,
        data: None,
    }
}

#[derive(Debug)]
struct Source(Vec<AudioFormat>);

impl RdpsndServerHandler for Source {
    fn get_formats(&self) -> &[AudioFormat] {
        &self.0
    }

    fn choose_format<'a>(&mut self, common: &'a [NegotiatedFormat]) -> Option<&'a NegotiatedFormat> {
        common.first()
    }

    fn start(&mut self, _: &NegotiatedFormat) -> Result<(), Box<dyn RdpsndError>> {
        Ok(())
    }

    fn stop(&mut self) {}
}

/// Counts the warnings about waves dropped for their format.
#[derive(Clone, Default)]
struct DropWarnings(Arc<Mutex<usize>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for DropWarnings {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Message(String);
        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn core::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }
        let mut message = Message(String::new());
        event.record(&mut message);
        if *event.metadata().level() == tracing::Level::WARN
            && message.0 == "Dropping waves in a format the client did not accept"
        {
            *self.0.lock().unwrap() += 1;
        }
    }
}

// oracle: mutant warning for every wave dropped, or never again after the first negotiation that dropped one
#[test]
fn waves_dropped_for_their_format_are_reported_once_per_negotiation() {
    let warnings = DropWarnings::default();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(warnings.clone()));
    let accepted = pcm(44_100);
    let other = pcm(48_000);
    let not_accepted = negotiate_formats(core::slice::from_ref(&other), core::slice::from_ref(&other)).remove(0);
    let (_rdpsnd, mut dvc) = RdpsndServer::new_dynamic(Box::new(Source(vec![accepted.clone()])));

    for negotiations in 1..=2 {
        dvc.start(CHANNEL_ID).unwrap();
        for pdu in [
            ClientAudioOutputPdu::AudioFormat(ClientAudioFormatPdu {
                version: Version::V8,
                flags: AudioFormatFlags::ALIVE,
                formats: vec![accepted.clone()],
                volume_left: 0,
                volume_right: 0,
                pitch: 0,
                dgram_port: 0,
            }),
            ClientAudioOutputPdu::QualityMode(QualityModePdu {
                quality_mode: QualityMode::High,
            }),
            ClientAudioOutputPdu::TrainingConfirm(TrainingConfirmPdu {
                timestamp: 0,
                pack_size: 0,
            }),
        ] {
            dvc.process(CHANNEL_ID, &encode_vec(&pdu).unwrap()).unwrap();
        }
        for _ in 0..3 {
            let sent = dvc.wave_in_format(&not_accepted, vec![0; 8], 0).unwrap();
            assert!(sent.is_none());
        }
        assert_eq!(*warnings.0.lock().unwrap(), negotiations);
        dvc.close(CHANNEL_ID);
    }
}
