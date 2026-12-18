//! Session descriptions in the dialect of the Microsoft real-time media stack (MSRTC).
//!
//! The Windows App client describes its DirectStream data channel with an `m=x-data` media section and selects how the
//! data travels with the `x-data-protocol` attribute: ` rtp` for the stack's own RTP data framing (see
//! [`crate::xdata`]), ` sctp` for a WebRTC data channel (SCTP over DTLS, [RFC 8831]).
//! Each side selects the protocols both list; when both remain, the media stack picks SCTP for its call type `wb` and
//! RTP for the others, and an answer lists the single protocol it selected.
//! See `PROTOCOL.md` for the evidence.
//!
//! The parser keeps every line; helpers extract what a DirectStream client needs from an answer: ICE credentials and
//! UDP candidates ([RFC 8839]), the DTLS fingerprint ([RFC 8122]) and role ([RFC 4145] `setup`), and the formats of the
//! application sharing video section.
//!
//! [RFC 8831]: https://www.rfc-editor.org/rfc/rfc8831
//! [RFC 8839]: https://www.rfc-editor.org/rfc/rfc8839
//! [RFC 8122]: https://www.rfc-editor.org/rfc/rfc8122
//! [RFC 4145]: https://www.rfc-editor.org/rfc/rfc4145#section-4

use core::fmt;
use core::fmt::Write as _;

use crate::pin::Fingerprint;

/// Media type of the DirectStream data section.
pub const DATA_MEDIA: &str = "x-data";

/// Media type of video sections, including application sharing.
pub const VIDEO_MEDIA: &str = "video";

/// `mid` the media stack gives its data section.
pub const DATA_MID: &str = "data_1";

/// `label` the media stack gives its data section.
pub const DATA_LABEL: &str = "data";

/// Label of the WebRTC data channel the DTLS client opens on the SCTP association.
pub const DATA_CHANNEL_LABEL: &str = "main-channel";

/// SCTP port of both ends of the association.
///
/// The media stack's session descriptions carry no `sctp-port` attribute; 5000 is the default of [RFC 8841] and of the
/// SCTP library the stack is built on.
///
/// [RFC 8841]: https://www.rfc-editor.org/rfc/rfc8841#section-5.1
// UNTESTED: the port a session host's SCTP stack listens on.
pub const SCTP_PORT: u16 = 5000;

/// Session-level bandwidth the media stack's pre-setup offer declares.
const SESSION_BANDWIDTH_KBPS: u32 = 50_000;

/// One way of carrying the data channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataProtocol {
    /// The media stack's RTP data framing ([`crate::xdata`]).
    Rtp,
    /// A WebRTC data channel over SCTP.
    Sctp,
}

/// How the data section carries the data channel (`x-data-protocol`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DataProtocols {
    /// The media stack's RTP data framing.
    pub rtp: bool,
    /// A WebRTC data channel over SCTP.
    pub sctp: bool,
}

impl DataProtocols {
    /// SCTP only.
    pub const SCTP: Self = Self { rtp: false, sctp: true };

    /// RTP only.
    pub const RTP: Self = Self { rtp: true, sctp: false };

    /// Both, which is what IronRDP offers by default.
    pub const BOTH: Self = Self { rtp: true, sctp: true };

    /// The protocol selected from the protocols both sides list, as the media stack selects it.
    ///
    /// When both remain, the media stack takes SCTP for its call type `wb` and RTP for the others; `tie` stands for
    /// that choice.
    /// `None` when the two sides share no protocol.
    pub fn select(self, remote: Self, tie: DataProtocol) -> Option<DataProtocol> {
        match (self.rtp && remote.rtp, self.sctp && remote.sctp) {
            (true, true) => Some(tie),
            (true, false) => Some(DataProtocol::Rtp),
            (false, true) => Some(DataProtocol::Sctp),
            (false, false) => None,
        }
    }

    /// Parses the attribute value: whitespace-separated `rtp` and `sctp` tokens; others are ignored.
    pub fn parse(value: &str) -> Self {
        let mut out = Self::default();
        for token in value.split_whitespace() {
            if token.eq_ignore_ascii_case("rtp") {
                out.rtp = true;
            } else if token.eq_ignore_ascii_case("sctp") {
                out.sctp = true;
            }
        }
        out
    }

    /// Formats the attribute value the way the media stack does: each token preceded by a space.
    pub fn to_attribute_value(self) -> String {
        let mut out = String::new();
        if self.rtp {
            out.push_str(" rtp");
        }
        if self.sctp {
            out.push_str(" sctp");
        }
        out
    }
}

/// DTLS role negotiation attribute ([RFC 4145] section 4).
///
/// [RFC 4145]: https://www.rfc-editor.org/rfc/rfc4145#section-4
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setup {
    /// Initiates the DTLS handshake (DTLS client).
    Active,
    /// Waits for the handshake (DTLS server).
    Passive,
    /// Either; only valid in an offer.
    ActPass,
}

impl Setup {
    fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            v if v.eq_ignore_ascii_case("active") => Some(Self::Active),
            v if v.eq_ignore_ascii_case("passive") => Some(Self::Passive),
            v if v.eq_ignore_ascii_case("actpass") => Some(Self::ActPass),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Passive => "passive",
            Self::ActPass => "actpass",
        }
    }

    /// The role the offerer takes when the answer carries `self`.
    pub fn offerer_role(self) -> Option<Self> {
        match self {
            Self::Active => Some(Self::Passive),
            Self::Passive => Some(Self::Active),
            Self::ActPass => None,
        }
    }
}

/// Error raised while parsing a session description or extracting an answer from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SdpError {
    /// A line is not `<type>=<value>`.
    MalformedLine(usize),
    /// An `m=` line has fewer than four fields.
    MalformedMedia(usize),
    /// The description has no media section of the given type.
    MissingMedia(&'static str),
    /// A required attribute is absent from the data section.
    MissingAttribute(&'static str),
    /// An attribute value could not be parsed.
    InvalidAttribute(&'static str),
    /// The answer selects no data protocol the offer listed.
    NoDataProtocol,
}

impl fmt::Display for SdpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedLine(line) => write!(f, "SDP line {line} is malformed"),
            Self::MalformedMedia(line) => write!(f, "SDP media line {line} is malformed"),
            Self::MissingMedia(media) => write!(f, "SDP has no {media} media section"),
            Self::MissingAttribute(name) => write!(f, "SDP data section has no {name} attribute"),
            Self::InvalidAttribute(name) => write!(f, "SDP {name} attribute is invalid"),
            Self::NoDataProtocol => f.write_str("SDP answer selects no offered data protocol"),
        }
    }
}

impl core::error::Error for SdpError {}

/// One `a=` line, split at its first colon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attribute {
    pub name: String,
    /// `None` for a property attribute such as `a=rtcp-mux`.
    pub value: Option<String>,
}

/// One `m=` section and the lines that follow it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaDescription {
    /// Media type, such as `x-data` or `video`.
    pub media: String,
    pub port: u16,
    pub protocol: String,
    /// Format list, payload type numbers for RTP profiles.
    pub formats: Vec<String>,
    pub attributes: Vec<Attribute>,
}

impl MediaDescription {
    /// Value of the first attribute with this name, compared case-insensitively.
    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|attribute| attribute.name.eq_ignore_ascii_case(name))
            .and_then(|attribute| attribute.value.as_deref())
    }

    /// Values of every attribute with this name.
    pub fn attributes<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.attributes
            .iter()
            .filter(move |attribute| attribute.name.eq_ignore_ascii_case(name))
            .filter_map(|attribute| attribute.value.as_deref())
    }

    /// Whether a property attribute is present.
    pub fn has_attribute(&self, name: &str) -> bool {
        self.attributes
            .iter()
            .any(|attribute| attribute.name.eq_ignore_ascii_case(name))
    }

    /// `rtpmap` entries as payload type and encoding name with clock rate, for example `(122, "X-H264UC/90000")`.
    pub fn rtp_maps(&self) -> impl Iterator<Item = (u8, &str)> + '_ {
        self.attributes("rtpmap").filter_map(|value| {
            let (payload_type, encoding) = value.split_once(' ')?;
            Some((payload_type.trim().parse().ok()?, encoding.trim()))
        })
    }
}

/// A parsed session description.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionDescription {
    /// Session-level attributes, before the first `m=` line.
    pub attributes: Vec<Attribute>,
    pub media: Vec<MediaDescription>,
}

impl SessionDescription {
    /// Parses a description; lines may end in CRLF or LF.
    pub fn parse(text: &str) -> Result<Self, SdpError> {
        let mut out = Self::default();
        for (index, line) in text.lines().enumerate() {
            let line = line.trim_end_matches('\r');
            if line.is_empty() {
                continue;
            }
            let (kind, value) = line.split_once('=').ok_or(SdpError::MalformedLine(index + 1))?;
            match kind {
                "m" => {
                    let mut fields = value.split_whitespace();
                    let (Some(media), Some(port), Some(protocol)) = (fields.next(), fields.next(), fields.next())
                    else {
                        return Err(SdpError::MalformedMedia(index + 1));
                    };
                    // A port may carry a `/<count>` suffix.
                    let port = port.split('/').next().unwrap_or(port);
                    out.media.push(MediaDescription {
                        media: media.to_owned(),
                        port: port.parse().map_err(|_| SdpError::MalformedMedia(index + 1))?,
                        protocol: protocol.to_owned(),
                        formats: fields.map(str::to_owned).collect(),
                        attributes: Vec::new(),
                    });
                }
                "a" => {
                    let attribute = match value.split_once(':') {
                        Some((name, value)) => Attribute {
                            name: name.to_owned(),
                            value: Some(value.to_owned()),
                        },
                        None => Attribute {
                            name: value.to_owned(),
                            value: None,
                        },
                    };
                    match out.media.last_mut() {
                        Some(media) => media.attributes.push(attribute),
                        None => out.attributes.push(attribute),
                    }
                }
                _ if kind.len() == 1 => {}
                _ => return Err(SdpError::MalformedLine(index + 1)),
            }
        }
        Ok(out)
    }

    /// The first media section of this type.
    pub fn media(&self, media: &str) -> Option<&MediaDescription> {
        self.media.iter().find(|description| description.media == media)
    }
}

/// An ICE candidate of a session description ([RFC 8839] section 5.1).
///
/// [RFC 8839]: https://www.rfc-editor.org/rfc/rfc8839#section-5.1
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IceCandidate {
    pub foundation: String,
    pub component: u16,
    /// Transport token as written: `UDP`, or `TCP-ACT` and `TCP-PASS` in the media stack's descriptions.
    pub transport: String,
    pub priority: u32,
    pub address: String,
    pub port: u16,
    /// Candidate type: `host`, `srflx`, `prflx` or `relay`.
    pub kind: String,
    /// `raddr` and `rport`, when present.
    pub related: Option<(String, u16)>,
}

impl IceCandidate {
    /// Parses a `candidate` attribute value, with or without the `candidate:` prefix.
    ///
    /// Extension attributes after the type and related address are ignored.
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        let value = value.strip_prefix("candidate:").unwrap_or(value);
        let mut fields = value.split_whitespace();
        let foundation = fields.next()?.to_owned();
        let component = fields.next()?.parse().ok()?;
        let transport = fields.next()?.to_owned();
        let priority = fields.next()?.parse().ok()?;
        let address = fields.next()?.to_owned();
        let port = fields.next()?.parse().ok()?;
        if fields.next()? != "typ" {
            return None;
        }
        let kind = fields.next()?.to_owned();
        let mut related_address = None;
        let mut related_port = None;
        while let Some(key) = fields.next() {
            match key {
                "raddr" => related_address = fields.next().map(str::to_owned),
                "rport" => related_port = fields.next().and_then(|port| port.parse().ok()),
                _ => {
                    let _ = fields.next();
                }
            }
        }
        Some(Self {
            foundation,
            component,
            transport,
            priority,
            address,
            port,
            kind,
            related: related_address.zip(related_port),
        })
    }

    /// Whether this is a UDP candidate.
    pub fn is_udp(&self) -> bool {
        self.transport.eq_ignore_ascii_case("udp")
    }

    /// Formats the attribute value without the `candidate:` prefix.
    pub fn to_attribute_value(&self) -> String {
        let mut out = format!(
            "{} {} {} {} {} {} typ {}",
            self.foundation, self.component, self.transport, self.priority, self.address, self.port, self.kind
        );
        if let Some((address, port)) = &self.related {
            let _ = write!(out, " raddr {address} rport {port}");
        }
        out
    }
}

/// What the client offers for its data channel.
#[derive(Debug, Clone)]
pub struct DataOffer {
    /// Address written in the `o=` and `c=` lines; the media stack writes a placeholder here.
    pub connection_address: String,
    /// Port of the `m=` line; the media stack writes a placeholder here.
    pub port: u16,
    pub ice_ufrag: String,
    pub ice_pwd: String,
    /// Candidate attribute values, without `candidate:`.
    pub candidates: Vec<String>,
    /// Fingerprint of the DTLS certificate the client presents.
    pub fingerprint: Fingerprint,
    pub setup: Setup,
    /// Protocols listed in `x-data-protocol`.
    pub protocols: DataProtocols,
    /// SSRCs of the data packets and retransmissions this end sends in the RTP data mode.
    pub ssrcs: Option<DataSsrcs>,
}

/// SSRCs of one end of the RTP data mode.
///
/// The media stack's pre-setup offer writes them as `a=x-ssrc-range:<ssrc>-<ssrc>` and
/// `a=ssrc-group:FID <ssrc> <rtx ssrc>`; its RTX sender needs the `FID` group to map retransmissions to an SSRC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataSsrcs {
    pub ssrc: u32,
    pub rtx_ssrc: u32,
}

impl DataSsrcs {
    /// Reads the SSRCs from a data section: the `FID` group first, else a single-SSRC `x-ssrc-range`.
    pub fn from_media(media: &MediaDescription) -> Option<Self> {
        let fid = media.attributes("ssrc-group").find_map(|value| {
            let mut fields = value.split_whitespace();
            if !fields.next()?.eq_ignore_ascii_case("FID") {
                return None;
            }
            let ssrc = fields.next()?.parse().ok()?;
            let rtx_ssrc = fields.next()?.parse().ok()?;
            Some(Self { ssrc, rtx_ssrc })
        });
        fid.or_else(|| {
            let (low, high) = media.attribute("x-ssrc-range")?.trim().split_once('-')?;
            let low: u32 = low.trim().parse().ok()?;
            let high: u32 = high.trim().parse().ok()?;
            // Without a FID group, retransmissions are told apart by payload type alone.
            (low == high).then_some(Self {
                ssrc: low,
                rtx_ssrc: low,
            })
        })
    }
}

impl DataOffer {
    /// Builds the offer, following the layout of the media stack's pre-setup data offer.
    ///
    /// The ICE, fingerprint and setup lines take the positions the media stack's description builder gives them.
    pub fn to_sdp(&self) -> String {
        let mut out = String::new();
        let address = &self.connection_address;
        let port = self.port;
        let _ = write!(
            out,
            "v=0\r\no=- 0 0 IN IP4 {address}\r\ns=session\r\nc=IN IP4 {address}\r\nb=CT:{SESSION_BANDWIDTH_KBPS}\r\nt=0 0\r\n"
        );
        let _ = write!(out, "a=group:BUNDLE {DATA_MID}\r\n");
        let _ = write!(out, "m={DATA_MEDIA} {port} RTP/SAVP 127 126\r\n");
        out.push_str("a=rtcp-fb:* nack\r\na=rtcp-rsize\r\n");
        let _ = write!(out, "a=label:{DATA_LABEL}\r\n");
        if let Some(ssrcs) = self.ssrcs {
            let _ = write!(out, "a=x-ssrc-range:{0}-{0}\r\n", ssrcs.ssrc);
            let _ = write!(out, "a=ssrc-group:FID {} {}\r\n", ssrcs.ssrc, ssrcs.rtx_ssrc);
        }
        let _ = write!(out, "a=ice-ufrag:{}\r\na=ice-pwd:{}\r\n", self.ice_ufrag, self.ice_pwd);
        for candidate in &self.candidates {
            let candidate = candidate.strip_prefix("candidate:").unwrap_or(candidate);
            let _ = write!(out, "a=candidate:{candidate}\r\n");
        }
        let _ = write!(out, "a=fingerprint:{}\r\n", self.fingerprint.to_sdp_value());
        let _ = write!(out, "a=setup:{}\r\n", self.setup.as_str());
        let _ = write!(out, "a=rtcp:{port}\r\na=mid:{DATA_MID}\r\n");
        out.push_str("a=rtpmap:127 x-data/90000\r\na=rtpmap:126 rtx/90000\r\na=fmtp:126 apt=127\r\na=rtcp-mux\r\n");
        let _ = write!(out, "a=x-data-protocol:{}\r\n", self.protocols.to_attribute_value());
        out
    }
}

/// What a DirectStream client needs from the answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataAnswer {
    pub ice_ufrag: String,
    pub ice_pwd: String,
    /// UDP candidates for component 1; TCP and the `x-candidate-ipv6` candidates are left out.
    pub candidates: Vec<IceCandidate>,
    pub fingerprint: Fingerprint,
    /// The DTLS role of the answerer.
    pub setup: Setup,
    /// Protocols listed in the answer's `x-data-protocol`.
    pub protocols: DataProtocols,
    /// The answerer's RTP data mode SSRCs, when the answer lists them.
    pub ssrcs: Option<DataSsrcs>,
    /// The application sharing video section, when the answer has one.
    pub video: Option<VideoSection>,
}

/// The application sharing video section of an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoSection {
    /// `label`, for example `applicationsharing-video`.
    pub label: Option<String>,
    /// Payload types and their encoding names.
    pub formats: Vec<(u8, String)>,
}

impl DataAnswer {
    /// Extracts the data channel parameters from an answer.
    ///
    /// ICE credentials and the fingerprint may be at session or media level; media level wins.
    pub fn from_sdp(text: &str) -> Result<Self, SdpError> {
        let description = SessionDescription::parse(text)?;
        let data = description
            .media(DATA_MEDIA)
            .ok_or(SdpError::MissingMedia(DATA_MEDIA))?;

        let session_attribute = |name: &str| {
            description
                .attributes
                .iter()
                .find(|attribute| attribute.name.eq_ignore_ascii_case(name))
                .and_then(|attribute| attribute.value.as_deref())
        };
        let attribute = |name: &'static str| {
            data.attribute(name)
                .or_else(|| session_attribute(name))
                .ok_or(SdpError::MissingAttribute(name))
        };

        let protocols = DataProtocols::parse(data.attribute("x-data-protocol").unwrap_or_default());
        if !protocols.rtp && !protocols.sctp {
            return Err(SdpError::NoDataProtocol);
        }

        let fingerprint =
            Fingerprint::from_sdp_value(attribute("fingerprint")?).ok_or(SdpError::InvalidAttribute("fingerprint"))?;
        let setup = Setup::parse(attribute("setup")?).ok_or(SdpError::InvalidAttribute("setup"))?;
        if setup == Setup::ActPass {
            return Err(SdpError::InvalidAttribute("setup"));
        }

        let candidates = data
            .attributes("candidate")
            .filter_map(IceCandidate::parse)
            .filter(|candidate| candidate.is_udp() && candidate.component == 1)
            .collect();

        let video = description
            .media
            .iter()
            .find(|media| {
                media.media == VIDEO_MEDIA
                    && media
                        .attribute("label")
                        .is_some_and(|label| label.starts_with("applicationsharing"))
            })
            .map(|media| VideoSection {
                label: media.attribute("label").map(str::to_owned),
                formats: media
                    .rtp_maps()
                    .map(|(payload_type, encoding)| (payload_type, encoding.to_owned()))
                    .collect(),
            });

        Ok(Self {
            ice_ufrag: attribute("ice-ufrag")?.trim().to_owned(),
            ice_pwd: attribute("ice-pwd")?.trim().to_owned(),
            candidates,
            fingerprint,
            setup,
            protocols,
            ssrcs: DataSsrcs::from_media(data),
            video,
        })
    }

    /// The protocol the answer selects among the offered ones.
    ///
    /// An answer from the media stack lists one protocol; when it lists both, the tie goes to `tie` as in
    /// [`DataProtocols::select`].
    pub fn selected_protocol(&self, offered: DataProtocols, tie: DataProtocol) -> Result<DataProtocol, SdpError> {
        offered.select(self.protocols, tie).ok_or(SdpError::NoDataProtocol)
    }
}
