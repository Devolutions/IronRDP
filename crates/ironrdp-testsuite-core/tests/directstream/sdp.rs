use ironrdp_directstream::pin::Fingerprint;
use ironrdp_directstream::sdp::{
    DataAnswer, DataOffer, DataProtocol, DataProtocols, DataSsrcs, IceCandidate, SdpError, SessionDescription, Setup,
};

fn fingerprint() -> Fingerprint {
    Fingerprint::from_bytes([0xAB; 32])
}

fn offer() -> DataOffer {
    DataOffer {
        connection_address: "192.0.2.10".to_owned(),
        port: 50000,
        ice_ufrag: "uFrg".to_owned(),
        ice_pwd: "passwordpasswordpassword".to_owned(),
        candidates: vec!["1 1 udp 2130706431 192.0.2.10 50000 typ host".to_owned()],
        fingerprint: fingerprint(),
        setup: Setup::ActPass,
        protocols: DataProtocols::SCTP,
        ssrcs: None,
    }
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Offer and answer
#[test]
fn offer_follows_the_media_stack_data_section() {
    let sdp = offer().to_sdp();
    let lines: Vec<&str> = sdp.split("\r\n").collect();
    assert_eq!(lines[0], "v=0");
    assert!(lines.contains(&"a=group:BUNDLE data_1"));
    assert!(lines.contains(&"m=x-data 50000 RTP/SAVP 127 126"));
    assert!(lines.contains(&"a=label:data"));
    assert!(lines.contains(&"a=mid:data_1"));
    assert!(lines.contains(&"a=rtpmap:127 x-data/90000"));
    assert!(lines.contains(&"a=fmtp:126 apt=127"));
    assert!(lines.contains(&"a=candidate:1 1 udp 2130706431 192.0.2.10 50000 typ host"));
    assert!(lines.contains(&"a=setup:actpass"));
    assert!(lines.contains(&"a=x-data-protocol: sctp"));
    let fingerprint_line = format!("a=fingerprint:{}", fingerprint().to_sdp_value());
    assert!(lines.contains(&fingerprint_line.as_str()));
    assert!(sdp.ends_with("\r\n"));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §RTP data mode
#[test]
fn rtp_offer_lists_both_protocols_and_its_ssrcs() {
    let mut offer = offer();
    offer.protocols = DataProtocols::BOTH;
    offer.ssrcs = Some(DataSsrcs {
        ssrc: 1000,
        rtx_ssrc: 2000,
    });
    let sdp = offer.to_sdp();
    let lines: Vec<&str> = sdp.split("\r\n").collect();
    assert!(lines.contains(&"a=x-data-protocol: rtp sctp"));
    let range = lines
        .iter()
        .position(|line| *line == "a=x-ssrc-range:1000-1000")
        .expect("range");
    assert_eq!(lines[range + 1], "a=ssrc-group:FID 1000 2000");
    // The pre-setup offer writes them after the label and before the ICE credentials.
    assert_eq!(lines[range - 1], "a=label:data");
    assert!(lines[range + 2].starts_with("a=ice-ufrag:"));

    let description = SessionDescription::parse(&sdp).expect("parse");
    let data = description.media("x-data").expect("data section");
    assert_eq!(
        DataSsrcs::from_media(data),
        Some(DataSsrcs {
            ssrc: 1000,
            rtx_ssrc: 2000
        })
    );
}

// oracle: property round-trip
#[test]
fn offer_parses_back() {
    let description = SessionDescription::parse(&offer().to_sdp()).expect("parse");
    let data = description.media("x-data").expect("data section");
    assert_eq!(data.port, 50000);
    assert_eq!(data.formats, ["127", "126"]);
    assert_eq!(data.attribute("ice-ufrag"), Some("uFrg"));
    assert!(data.has_attribute("rtcp-mux"));
    assert_eq!(
        data.rtp_maps().collect::<Vec<_>>(),
        [(127, "x-data/90000"), (126, "rtx/90000")]
    );
}

/// An answer shaped like the media stack's descriptions: MS-ICE2 TCP candidates, IPv6 candidates in their own
/// attribute, and an application sharing video section.
fn answer(protocols: &str, setup: &str) -> String {
    let fingerprint = fingerprint().to_sdp_value();
    format!(
        "v=0\r\no=- 0 0 IN IP4 198.51.100.7\r\ns=session\r\nc=IN IP4 198.51.100.7\r\nb=CT:99980\r\nt=0 0\r\n\
         a=group:BUNDLE data_1\r\n\
         m=x-data 21730 RTP/SAVP 127 126\r\n\
         a=label:data\r\na=ice-ufrag:d3sA\r\na=ice-pwd:hostpasswordhostpassword\r\n\
         a=candidate:1 1 UDP 2130706431 198.51.100.7 21730 typ host \r\n\
         a=candidate:1 2 UDP 2130705918 198.51.100.7 21731 typ host \r\n\
         a=x-candidate-ipv6:2 1 UDP 2130705919 2001:db8::7 28584 typ host \r\n\
         a=candidate:3 1 UDP 184548351 203.0.113.9 27882 typ relay raddr 198.51.100.7 rport 11632 \r\n\
         a=candidate:4 1 TCP-PASS 174455295 203.0.113.9 28276 typ relay raddr 198.51.100.7 rport 30667 \r\n\
         a=candidate:7 1 TCP-ACT 174846975 203.0.113.9 28276 typ relay raddr 198.51.100.7 rport 30667 \r\n\
         a=fingerprint:{fingerprint}\r\na=setup:{setup}\r\na=mid:data_1\r\na=rtcp-mux\r\n\
         a=x-data-protocol:{protocols}\r\n\
         m=video 14606 RTP/SAVP 122 107 123\r\n\
         a=label:applicationsharing-video\r\n\
         a=rtpmap:122 X-H264UC/90000\r\na=fmtp:122 packetization-mode=1;mst-mode=NI-TC\r\n\
         a=rtpmap:107 H264/90000\r\na=rtpmap:123 x-ulpfecuc/90000\r\n"
    )
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Offer and answer
#[test]
fn answer_yields_udp_candidates_fingerprint_role_and_video() {
    let answer = DataAnswer::from_sdp(&answer(" sctp", "passive")).expect("answer");
    assert_eq!(answer.ice_ufrag, "d3sA");
    assert_eq!(answer.ice_pwd, "hostpasswordhostpassword");
    assert_eq!(answer.fingerprint, fingerprint());
    assert_eq!(answer.setup, Setup::Passive);
    // oracle: spec RFC 4145 §4.1
    assert_eq!(answer.setup.offerer_role(), Some(Setup::Active));

    let addresses: Vec<(&str, u16, &str)> = answer
        .candidates
        .iter()
        .map(|candidate| (candidate.address.as_str(), candidate.port, candidate.kind.as_str()))
        .collect();
    assert_eq!(
        addresses,
        [("198.51.100.7", 21730, "host"), ("203.0.113.9", 27882, "relay")]
    );
    assert_eq!(
        answer.candidates[1].to_attribute_value(),
        "3 1 UDP 184548351 203.0.113.9 27882 typ relay raddr 198.51.100.7 rport 11632"
    );

    let video = answer.video.expect("video section");
    assert_eq!(video.label.as_deref(), Some("applicationsharing-video"));
    assert_eq!(video.formats[0], (122, "X-H264UC/90000".to_owned()));
    assert_eq!(video.formats[1], (107, "H264/90000".to_owned()));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §RTP data mode
#[test]
fn answer_selects_the_protocol_it_lists() {
    let rtp = DataAnswer::from_sdp(&answer(" rtp", "passive")).expect("answer");
    assert_eq!(rtp.protocols, DataProtocols::RTP);
    assert_eq!(
        rtp.selected_protocol(DataProtocols::BOTH, DataProtocol::Sctp),
        Ok(DataProtocol::Rtp)
    );
    assert_eq!(
        rtp.selected_protocol(DataProtocols::SCTP, DataProtocol::Sctp),
        Err(SdpError::NoDataProtocol)
    );
    let sctp = DataAnswer::from_sdp(&answer(" sctp", "passive")).expect("answer");
    assert_eq!(
        sctp.selected_protocol(DataProtocols::BOTH, DataProtocol::Rtp),
        Ok(DataProtocol::Sctp)
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §RTP data mode
#[test]
fn answer_without_a_data_protocol_is_rejected() {
    assert_eq!(
        DataAnswer::from_sdp(&answer(" bogus", "passive")),
        Err(SdpError::NoDataProtocol)
    );
}

// oracle: spec RFC 4145 §4.1
#[test]
fn answer_with_actpass_is_rejected() {
    assert_eq!(
        DataAnswer::from_sdp(&answer(" sctp", "actpass")),
        Err(SdpError::InvalidAttribute("setup"))
    );
}

// oracle: property round-trip
#[test]
fn data_protocols_round_trip() {
    let both = DataProtocols::parse(" rtp sctp");
    assert_eq!(both, DataProtocols { rtp: true, sctp: true });
    assert_eq!(both.to_attribute_value(), " rtp sctp");
    assert_eq!(DataProtocols::parse("bogus"), DataProtocols::default());
}

// oracle: spec RFC 8839 §5.1
#[test]
fn candidate_parses_with_or_without_prefix_and_ignores_extensions() {
    let candidate = IceCandidate::parse(
        "candidate:842163049 1 udp 1677729535 203.0.113.1 3478 typ srflx raddr 0.0.0.0 rport 0 generation 0",
    )
    .expect("candidate");
    assert_eq!(candidate.component, 1);
    assert!(candidate.is_udp());
    assert_eq!(candidate.related, Some(("0.0.0.0".to_owned(), 0)));
    assert!(IceCandidate::parse("1 1 udp 1 192.0.2.1 1 host").is_none());
}

// oracle: spec RFC 8866 §5
#[test]
fn malformed_lines_are_reported() {
    assert_eq!(
        SessionDescription::parse("v=0\r\nbogus\r\n"),
        Err(SdpError::MalformedLine(2))
    );
    assert_eq!(
        SessionDescription::parse("m=x-data\r\n"),
        Err(SdpError::MalformedMedia(1))
    );
}
