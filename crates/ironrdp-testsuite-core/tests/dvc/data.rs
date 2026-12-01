use super::*;

const CHANNEL_ID: u32 = 0x03;
const PREFIX: [u8; 2] = [0x30, 0x03];
const DATA: [u8; 12] = [0x71; 12];

static ENCODED: OnceLock<Vec<u8>> = OnceLock::new();
static DECODED_CLIENT: OnceLock<DrdynvcClientPdu> = OnceLock::new();
static DECODED_SERVER: OnceLock<DrdynvcServerPdu> = OnceLock::new();

fn encoded() -> &'static Vec<u8> {
    ENCODED.get_or_init(|| {
        let mut result = PREFIX.to_vec();
        result.extend(&DATA);
        result
    })
}

fn decoded_client() -> &'static DrdynvcClientPdu {
    DECODED_CLIENT.get_or_init(|| DrdynvcClientPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(CHANNEL_ID, DATA.to_vec()))))
}

fn decoded_server() -> &'static DrdynvcServerPdu {
    DECODED_SERVER.get_or_init(|| DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(CHANNEL_ID, DATA.to_vec()))))
}

#[test]
fn decodes_data() {
    test_decodes(encoded(), decoded_client());
    test_decodes(encoded(), decoded_server());
}

#[test]
fn encodes_data() {
    test_encodes(decoded_client(), encoded());
    test_encodes(decoded_server(), encoded());
}

#[test]
fn an_empty_message_emits_one_header_only_data_pdu() {
    let messages = ironrdp_dvc::encode_dvc_messages(
        7,
        vec![Box::new(TestPayload(Vec::new()))],
        ironrdp_svc::ChannelFlags::SHOW_PROTOCOL,
    )
    .unwrap();
    // oracle: mutant discarding an empty DVC message in encode_dvc_messages instead of emitting a PDU.
    assert_eq!(messages.len(), 1, "an empty DVC message must not be discarded");
    // oracle: spec MS-RDPEDYC §2.2.3.2.
    assert_eq!(
        messages[0].encode_unframed_pdu().unwrap(),
        [
            0x30, // DATA command, no reserved flags, one-byte channel ID.
            0x07, // ChannelId.
        ]
    );
}

// oracle: mutant splitting a message of DrdynvcDataPdu::MAX_DATA_SIZE (1,590) bytes into DYNVC_DATA_FIRST.
#[test]
fn the_largest_unfragmented_message_uses_a_data_pdu() {
    let payload = vec![0x42; DrdynvcDataPdu::MAX_DATA_SIZE];
    let messages = ironrdp_dvc::encode_dvc_messages(
        7,
        vec![Box::new(TestPayload(payload.clone()))],
        ironrdp_svc::ChannelFlags::empty(),
    )
    .unwrap();
    assert_eq!(messages.len(), 1);
    let wire = messages[0].encode_unframed_pdu().unwrap();
    // oracle: spec MS-RDPEDYC §2.2.3.2 and §3.1.5.1.1.
    let decoded = ironrdp_core::decode::<DrdynvcServerPdu>(&wire).unwrap();
    let DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(data)) = decoded else {
        panic!("a 1590-byte message must use one DATA PDU, not DATA_FIRST");
    };
    assert_eq!(data.data(), payload);
}

// oracle: spec MS-RDPEDYC §2.2.3.1 and §2.2.3.2.
#[test]
fn encoded_batch_addresses_all_fragments_to_the_requested_channel() {
    let payload = vec![0x42; DrdynvcDataPdu::MAX_DATA_SIZE + 1];
    let batch = ironrdp_dvc::DvcMessageBatch::encode(
        0x1234,
        vec![Box::new(TestPayload(payload.clone()))],
        ironrdp_svc::ChannelFlags::empty(),
    )
    .unwrap();
    assert_eq!(batch.channel_id(), 0x1234);
    assert_eq!(batch.messages().len(), 2);
    let mut decoded_payload = Vec::new();
    for (index, message) in batch.messages().iter().enumerate() {
        let wire = message.encode_unframed_pdu().unwrap();
        let DrdynvcClientPdu::Data(pdu) = ironrdp_core::decode::<DrdynvcClientPdu>(&wire).unwrap() else {
            panic!("batch contains a non-data PDU");
        };
        assert_eq!(pdu.channel_id(), 0x1234);
        match pdu {
            DrdynvcDataPdu::DataFirst(first) if index == 0 => {
                assert_eq!(first.length(), u32::try_from(payload.len()).unwrap());
                decoded_payload.extend_from_slice(first.data());
            }
            DrdynvcDataPdu::Data(data) if index != 0 => decoded_payload.extend_from_slice(data.data()),
            _ => panic!("unexpected fragment"),
        }
    }
    assert_eq!(decoded_payload, payload);
}
