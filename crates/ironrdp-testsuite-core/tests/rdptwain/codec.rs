use ironrdp_core::{Encode as _, encode_vec};
use ironrdp_rdptwain::pdu::TwainChannelPdu;
use ironrdp_rdptwain::twain::{
    Capability, Container, Fix32, Frame, Identity, ImageInfo, ImageLayout, ImageMemXfer, PendingXfers, Range,
    RequestBody, ResponseBody, SetupFileXfer, SetupMemXfer, Status, TwStr, TwainRequest, TwainResponse, Version,
    item_size,
};
use proptest::collection::vec;
use proptest::prelude::*;

fn any_str<const N: usize>() -> impl Strategy<Value = TwStr<N>> {
    prop::array::uniform::<_, N>(any::<u8>()).prop_map(TwStr)
}

fn any_fix32() -> impl Strategy<Value = Fix32> {
    (any::<i16>(), any::<u16>()).prop_map(|(whole, frac)| Fix32 { whole, frac })
}

fn any_identity() -> impl Strategy<Value = Identity> {
    (
        any::<u32>(),
        (any::<u16>(), any::<u16>(), any::<u16>(), any::<u16>(), any_str()),
        (any::<u16>(), any::<u16>(), any::<u32>()),
        (any_str(), any_str(), any_str()),
    )
        .prop_map(
            |(
                id,
                (major_num, minor_num, language, country, info),
                (protocol_major, protocol_minor, supported_groups),
                (manufacturer, product_family, product_name),
            )| Identity {
                id,
                version: Version {
                    major_num,
                    minor_num,
                    language,
                    country,
                    info,
                },
                protocol_major,
                protocol_minor,
                supported_groups,
                manufacturer,
                product_family,
                product_name,
            },
        )
}

/// Generates item types with a known size, and with `unsized_types`, also types the proxy serializes without items.
fn any_items(unsized_types: bool, max_items: u32) -> impl Strategy<Value = (u16, u32, Vec<u8>)> {
    let max_type: u16 = if unsized_types { 16 } else { 12 };
    (0..=max_type, 0..=max_items).prop_flat_map(|(item_type, num_items)| {
        let len = item_size(item_type) * usize::try_from(num_items).unwrap();
        vec(any::<u8>(), len).prop_map(move |items| (item_type, num_items, items))
    })
}

fn any_capability(unsized_types: bool) -> impl Strategy<Value = Capability> {
    let container = prop_oneof![
        any_items(unsized_types, 4).prop_map(|(item_type, num_items, items)| Container::Array {
            item_type,
            num_items,
            items,
        }),
        (any_items(unsized_types, 4), any::<u32>(), any::<u32>()).prop_map(
            |((item_type, num_items, items), current_index, default_index)| Container::Enumeration {
                item_type,
                num_items,
                current_index,
                default_index,
                items,
            }
        ),
        any_items(unsized_types, 1)
            .prop_filter("one value holds one item", move |(item_type, num_items, _)| {
                *num_items == 1 || (unsized_types && item_size(*item_type) == 0)
            })
            .prop_map(|(item_type, _, item)| Container::OneValue { item_type, item }),
        (any::<u16>(), any::<[u32; 5]>()).prop_map(|(item_type, [min, max, step, default, current])| {
            Container::Range(Range {
                item_type,
                min_value: min,
                max_value: max,
                step_size: step,
                default_value: default,
                current_value: current,
            })
        }),
        (7u16..).prop_map(Container::Other),
    ];
    (any::<u16>(), container).prop_map(|(cap, container)| Capability { cap, container })
}

fn any_image_mem_xfer() -> impl Strategy<Value = ImageMemXfer> {
    (any::<u16>(), any::<[u32; 8]>()).prop_map(
        |(
            compression,
            [
                bytes_per_row,
                columns,
                rows,
                x_offset,
                y_offset,
                bytes_written,
                memory_flags,
                memory_length,
            ],
        )| {
            ImageMemXfer {
                compression,
                bytes_per_row,
                columns,
                rows,
                x_offset,
                y_offset,
                bytes_written,
                memory_flags,
                memory_length,
            }
        },
    )
}

fn any_image_layout() -> impl Strategy<Value = ImageLayout> {
    ([any_fix32(), any_fix32(), any_fix32(), any_fix32()], any::<[u32; 3]>()).prop_map(
        |([left, top, right, bottom], [document_number, page_number, frame_number])| ImageLayout {
            frame: Frame {
                left,
                top,
                right,
                bottom,
            },
            document_number,
            page_number,
            frame_number,
        },
    )
}

fn any_setup_file_xfer() -> impl Strategy<Value = SetupFileXfer> {
    (any_str(), any::<u16>(), any::<i16>()).prop_map(|(file_name, format, v_ref_num)| SetupFileXfer {
        file_name,
        format,
        v_ref_num,
    })
}

fn any_image_info() -> impl Strategy<Value = ImageInfo> {
    (
        (any_fix32(), any_fix32(), any::<i32>(), any::<i32>()),
        (any::<i16>(), any::<[i16; 8]>(), any::<i16>()),
        (any::<u16>(), any::<i16>(), any::<u16>()),
    )
        .prop_map(
            |(
                (x_resolution, y_resolution, image_width, image_length),
                (samples_per_pixel, bits_per_sample, bits_per_pixel),
                (planar, pixel_type, compression),
            )| ImageInfo {
                x_resolution,
                y_resolution,
                image_width,
                image_length,
                samples_per_pixel,
                bits_per_sample,
                bits_per_pixel,
                planar,
                pixel_type,
                compression,
            },
        )
}

fn any_request() -> impl Strategy<Value = TwainRequest> {
    let body = prop_oneof![
        proptest::option::of(any_identity()).prop_map(RequestBody::Identity),
        any_capability(false).prop_map(RequestBody::Capability),
        (any::<u16>(), any::<u16>()).prop_map(|(show_ui, modal_ui)| RequestBody::UserInterface { show_ui, modal_ui }),
        Just(RequestBody::SetupMemXfer),
        Just(RequestBody::Status),
        Just(RequestBody::PendingXfers),
        any::<u32>().prop_map(RequestBody::XferGroup),
        vec(any::<u8>(), 0..16).prop_map(RequestBody::CustomDsData),
        Just(RequestBody::ImageInfo),
        Just(RequestBody::ImageNativeXfer),
        any_image_mem_xfer().prop_map(RequestBody::ImageMemXfer),
        any_image_layout().prop_map(RequestBody::ImageLayout),
        any_setup_file_xfer().prop_map(RequestBody::SetupFileXfer),
        proptest::option::of(any::<u32>()).prop_map(|offset| RequestBody::ImageFileXfer { offset }),
    ];
    (any::<u16>(), body).prop_map(|(msg, body)| TwainRequest { msg, body })
}

fn any_response() -> impl Strategy<Value = TwainResponse> {
    let body = prop_oneof![
        any_identity().prop_map(ResponseBody::Identity),
        any_capability(true).prop_map(ResponseBody::Capability),
        Just(ResponseBody::UserInterface),
        any::<[u32; 3]>().prop_map(|[min_buf_size, max_buf_size, preferred]| ResponseBody::SetupMemXfer(
            SetupMemXfer {
                min_buf_size,
                max_buf_size,
                preferred,
            }
        )),
        (any::<u16>(), any::<u16>())
            .prop_map(|(condition_code, data)| ResponseBody::Status(Status { condition_code, data })),
        (any::<u16>(), any::<u32>()).prop_map(|(count, eoj)| ResponseBody::PendingXfers(PendingXfers { count, eoj })),
        any::<u32>().prop_map(ResponseBody::XferGroup),
        vec(any::<u8>(), 0..16).prop_map(ResponseBody::CustomDsData),
        any_image_info().prop_map(ResponseBody::ImageInfo),
        vec(any::<u8>(), 0..64).prop_map(ResponseBody::ImageNativeXfer),
        (any_image_mem_xfer(), vec(any::<u8>(), 0..16))
            .prop_map(|(xfer, buffer)| ResponseBody::ImageMemXfer { xfer, buffer }),
        any_image_layout().prop_map(ResponseBody::ImageLayout),
        any_setup_file_xfer().prop_map(ResponseBody::SetupFileXfer),
        (any::<u32>(), any::<u32>(), vec(any::<u8>(), 0..16)).prop_map(|(total_size, offset, chunk)| {
            ResponseBody::ImageFileXfer {
                total_size,
                offset,
                chunk,
            }
        }),
    ];
    (any::<u16>(), body).prop_map(|(return_code, body)| TwainResponse { return_code, body })
}

fn any_channel_pdu() -> impl Strategy<Value = TwainChannelPdu> {
    prop_oneof![
        (any::<u32>(), any::<u32>()).prop_map(|(version, flags)| TwainChannelPdu::ServerReady { version, flags }),
        (any::<u32>(), any::<u32>()).prop_map(|(version, flags)| TwainChannelPdu::ClientReady { version, flags }),
        vec(any::<u8>(), 0..64).prop_map(TwainChannelPdu::TwainMessage),
    ]
}

proptest! {
    // oracle: property round-trip
    #[test]
    fn request_round_trips_through_encode_and_decode(request in any_request()) {
        let bytes = encode_vec(&request).expect("encode request");

        prop_assert_eq!(bytes.len(), request.size());
        prop_assert_eq!(ironrdp_core::decode::<TwainRequest>(&bytes).expect("decode request"), request);
    }

    // oracle: property round-trip
    #[test]
    fn response_round_trips_through_encode_and_decode(response in any_response()) {
        let bytes = encode_vec(&response).expect("encode response");

        prop_assert_eq!(bytes.len(), response.size());
        prop_assert_eq!(ironrdp_core::decode::<TwainResponse>(&bytes).expect("decode response"), response);
    }

    // oracle: property round-trip
    #[test]
    fn channel_pdu_round_trips_through_encode_and_decode(pdu in any_channel_pdu()) {
        let bytes = encode_vec(&pdu).expect("encode PDU");

        prop_assert_eq!(ironrdp_core::decode::<TwainChannelPdu>(&bytes).expect("decode PDU"), pdu);
    }
}
