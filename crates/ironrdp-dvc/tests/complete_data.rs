use std::sync::{Arc, Mutex};

use ironrdp_bulk as _;
use ironrdp_core::encode_vec;
use ironrdp_dvc::pdu::{ClosePdu, CreateRequestPdu, DataFirstPdu, DataPdu, DrdynvcDataPdu, DrdynvcServerPdu};
use ironrdp_dvc::{DEFAULT_MAX_MESSAGE_SIZE, DrdynvcClient, DvcClientProcessor, DvcMessage, DvcProcessor};
use ironrdp_pdu::PduResult;
use ironrdp_svc::SvcProcessor as _;
use tracing as _;

const CHANNEL_ID: u32 = 7;
const CHANNEL_NAME: &str = "test::bounded-reassembly";
const MAX_MESSAGE_SIZE: usize = 4;

struct RecordingProcessor {
    limit: Option<usize>,
    messages: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl DvcProcessor for RecordingProcessor {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn max_message_size(&self) -> Option<usize> {
        self.limit
    }

    fn start(&mut self, _channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        Ok(Vec::new())
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        self.messages.lock().expect("test message lock").push(payload.to_vec());
        Ok(Vec::new())
    }
}

ironrdp_core::impl_as_any!(RecordingProcessor);

impl DvcClientProcessor for RecordingProcessor {}

fn client() -> (DrdynvcClient, Arc<Mutex<Vec<Vec<u8>>>>) {
    client_with_limit(Some(MAX_MESSAGE_SIZE))
}

fn client_with_limit(limit: Option<usize>) -> (DrdynvcClient, Arc<Mutex<Vec<Vec<u8>>>>) {
    open_on(DrdynvcClient::new(), limit)
}

/// Opens the recording channel, with processor limit `limit`, on `client`.
fn open_on(client: DrdynvcClient, limit: Option<usize>) -> (DrdynvcClient, Arc<Mutex<Vec<Vec<u8>>>>) {
    let messages = Arc::new(Mutex::new(Vec::new()));
    let processor = RecordingProcessor {
        limit,
        messages: Arc::clone(&messages),
    };
    let mut client = client.with_dynamic_channel(processor);
    create_channel(&mut client);
    (client, messages)
}

fn create_channel(client: &mut DrdynvcClient) {
    let create = DrdynvcServerPdu::Create(CreateRequestPdu::new(CHANNEL_ID, CHANNEL_NAME.to_owned()));
    client
        .process(&encode_vec(&create).expect("encode create request"))
        .expect("create dynamic channel");
}

fn send(client: &mut DrdynvcClient, pdu: DrdynvcDataPdu) -> PduResult<usize> {
    client
        .process(&encode_vec(&pdu).expect("encode DVC data"))
        .map(|responses| responses.len())
}

#[test]
fn fragmented_message_at_exact_cap_is_accepted() {
    let (mut client, messages) = client();

    assert_eq!(
        send(
            &mut client,
            DrdynvcDataPdu::DataFirst(DataFirstPdu::new(CHANNEL_ID, 4, vec![9, 10, 11, 12])),
        )
        .expect("complete DataFirst"),
        0
    );
    assert_eq!(
        send(
            &mut client,
            DrdynvcDataPdu::DataFirst(DataFirstPdu::new(CHANNEL_ID, 4, vec![1, 2])),
        )
        .expect("first fragment"),
        0
    );
    assert_eq!(
        send(&mut client, DrdynvcDataPdu::Data(DataPdu::new(CHANNEL_ID, vec![3, 4])),).expect("final fragment"),
        0
    );

    assert_eq!(
        *messages.lock().expect("test message lock"),
        [vec![9, 10, 11, 12], vec![1, 2, 3, 4]]
    );
}

#[test]
fn advertised_total_over_cap_is_rejected_without_retaining_first_fragment() {
    let (mut client, messages) = client();

    assert!(
        send(
            &mut client,
            DrdynvcDataPdu::DataFirst(DataFirstPdu::new(CHANNEL_ID, 5, vec![0xaa, 0xbb])),
        )
        .is_err()
    );
    assert!(send(&mut client, DrdynvcDataPdu::Data(DataPdu::new(CHANNEL_ID, vec![0xcc])),).is_ok());

    assert_eq!(*messages.lock().expect("test message lock"), [vec![0xcc]]);
}

#[test]
fn first_fragment_bytes_over_cap_are_rejected_without_dispatch() {
    let (mut client, messages) = client();

    assert!(
        send(
            &mut client,
            DrdynvcDataPdu::DataFirst(DataFirstPdu::new(CHANNEL_ID, 4, vec![1, 2, 3, 4, 5])),
        )
        .is_err()
    );

    assert!(messages.lock().expect("test message lock").is_empty());
}

#[test]
fn later_fragment_overrun_is_rejected_without_dispatch() {
    let (mut client, messages) = client();

    assert!(
        send(
            &mut client,
            DrdynvcDataPdu::DataFirst(DataFirstPdu::new(CHANNEL_ID, 4, vec![1, 2])),
        )
        .is_ok()
    );
    assert!(
        send(
            &mut client,
            DrdynvcDataPdu::Data(DataPdu::new(CHANNEL_ID, vec![3, 4, 5])),
        )
        .is_err()
    );
    assert!(send(&mut client, DrdynvcDataPdu::Data(DataPdu::new(CHANNEL_ID, vec![9])),).is_ok());

    assert_eq!(*messages.lock().expect("test message lock"), [vec![9]]);
}

#[test]
fn valid_new_message_proceeds_after_fragment_overrun() {
    let (mut client, messages) = client();

    assert!(
        send(
            &mut client,
            DrdynvcDataPdu::DataFirst(DataFirstPdu::new(CHANNEL_ID, 4, vec![1, 2])),
        )
        .is_ok()
    );
    assert!(
        send(
            &mut client,
            DrdynvcDataPdu::Data(DataPdu::new(CHANNEL_ID, vec![3, 4, 5])),
        )
        .is_err()
    );
    assert!(
        send(
            &mut client,
            DrdynvcDataPdu::DataFirst(DataFirstPdu::new(CHANNEL_ID, 3, vec![6])),
        )
        .is_ok()
    );
    assert!(send(&mut client, DrdynvcDataPdu::Data(DataPdu::new(CHANNEL_ID, vec![7, 8])),).is_ok());

    assert_eq!(*messages.lock().expect("test message lock"), [vec![6, 7, 8]]);
}

#[test]
fn unfragmented_messages_are_rejected_only_when_over_cap() {
    let (mut client, messages) = client();

    assert!(
        send(
            &mut client,
            DrdynvcDataPdu::Data(DataPdu::new(CHANNEL_ID, vec![1, 2, 3, 4])),
        )
        .is_ok()
    );
    assert!(
        send(
            &mut client,
            DrdynvcDataPdu::Data(DataPdu::new(CHANNEL_ID, vec![1, 2, 3, 4, 5])),
        )
        .is_err()
    );

    assert_eq!(*messages.lock().expect("test message lock"), [vec![1, 2, 3, 4]]);
}

fn declared(total: usize) -> DrdynvcDataPdu {
    DrdynvcDataPdu::DataFirst(DataFirstPdu::new(
        CHANNEL_ID,
        u32::try_from(total).expect("total fits u32"),
        vec![0; 1],
    ))
}

// oracle: mutant rejecting a declared total equal to the default limit; the limit is inclusive.
#[test]
fn default_limit_accepts_declared_total_at_the_limit() {
    let (mut client, _) = client_with_limit(None);

    assert!(send(&mut client, declared(DEFAULT_MAX_MESSAGE_SIZE)).is_ok());
}

// oracle: regression #2092, a declared total with no limit set was kept until it arrived.
#[test]
fn default_limit_rejects_declared_total_one_byte_over() {
    let (mut client, messages) = client_with_limit(None);

    assert!(send(&mut client, declared(DEFAULT_MAX_MESSAGE_SIZE + 1)).is_err());
    // Nothing was retained: a fresh small message completes on its own.
    assert!(send(&mut client, DrdynvcDataPdu::Data(DataPdu::new(CHANNEL_ID, vec![9]))).is_ok());
    assert_eq!(*messages.lock().expect("test message lock"), [vec![9]]);
}

// oracle: mutant ignoring the processor's limit in favour of the default.
#[test]
fn processor_limit_raises_the_default() {
    let (mut client, _) = client_with_limit(Some(DEFAULT_MAX_MESSAGE_SIZE + 1));

    assert!(send(&mut client, declared(DEFAULT_MAX_MESSAGE_SIZE + 1)).is_ok());
}

// oracle: mutant ignoring the client-wide limit for a channel whose processor sets none.
#[test]
fn client_limit_raises_the_default() {
    let (mut client, _) = open_on(
        DrdynvcClient::new().with_max_message_size(DEFAULT_MAX_MESSAGE_SIZE + 1),
        None,
    );

    assert!(send(&mut client, declared(DEFAULT_MAX_MESSAGE_SIZE + 1)).is_ok());
}

// oracle: mutant preferring the client-wide limit over the processor's own.
#[test]
fn processor_limit_overrides_the_client_limit() {
    let (mut client, _) = open_on(
        DrdynvcClient::new().with_max_message_size(DEFAULT_MAX_MESSAGE_SIZE),
        Some(MAX_MESSAGE_SIZE),
    );

    assert!(send(&mut client, declared(MAX_MESSAGE_SIZE + 1)).is_err());
}

// oracle: mutant attaching an established channel without the client-wide limit.
#[test]
fn established_channel_keeps_the_client_limit() {
    let processor = RecordingProcessor {
        limit: None,
        messages: Arc::new(Mutex::new(Vec::new())),
    };
    let mut client = DrdynvcClient::new().with_max_message_size(DEFAULT_MAX_MESSAGE_SIZE + 1);
    client
        .attach_established_dynamic_channel(CHANNEL_ID, processor)
        .expect("attach established channel");

    assert!(send(&mut client, declared(DEFAULT_MAX_MESSAGE_SIZE + 1)).is_ok());
}

// oracle: mutant resetting a channel kept for reopening to the default limit instead of the client-wide one.
#[test]
fn reopened_channel_keeps_the_client_limit() {
    let (mut client, _) = open_on(
        DrdynvcClient::new().with_max_message_size(DEFAULT_MAX_MESSAGE_SIZE + 1),
        None,
    );
    let close = DrdynvcServerPdu::Close(ClosePdu::new(CHANNEL_ID));
    client
        .process(&encode_vec(&close).expect("encode close request"))
        .expect("close dynamic channel");
    create_channel(&mut client);

    assert!(send(&mut client, declared(DEFAULT_MAX_MESSAGE_SIZE + 1)).is_ok());
}

// oracle: regression #2092, an incomplete message stayed retained after its sequence was rejected.
#[test]
fn rejected_total_clears_an_unterminated_sequence() {
    let (mut client, messages) = client();

    assert!(send(&mut client, declared(MAX_MESSAGE_SIZE)).is_ok());
    assert!(send(&mut client, declared(MAX_MESSAGE_SIZE + 1)).is_err());
    // A stray continuation must not complete the discarded sequence: it is an unfragmented message now.
    assert!(send(&mut client, DrdynvcDataPdu::Data(DataPdu::new(CHANNEL_ID, vec![5]))).is_ok());

    assert_eq!(*messages.lock().expect("test message lock"), [vec![5]]);
}
