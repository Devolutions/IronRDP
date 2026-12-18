mod active_stage;
mod autodetect;
mod connection_activation;
mod drawing_orders;
mod fast_path;
mod fastpath_input;
mod heartbeat;
mod image;
pub(crate) mod rfx;
mod save_session_info;
mod server_notifications;

#[cfg(test)]
mod tests {
    use ironrdp_pdu::rdp::capability_sets::{CodecProperty, client_codecs_capabilities};

    #[test]
    fn test_codecs_capabilities() {
        let config = &[];
        let _capabilities = client_codecs_capabilities(config).unwrap();

        let config = &["badcodec"];
        assert!(client_codecs_capabilities(config).is_err());

        let config = &["remotefx:on"];
        let capabilities = client_codecs_capabilities(config).unwrap();
        assert!(
            capabilities
                .0
                .iter()
                .any(|cap| matches!(cap.property, CodecProperty::RemoteFx(_)))
        );

        let config = &["remotefx:off"];
        let capabilities = client_codecs_capabilities(config).unwrap();
        assert!(
            !capabilities
                .0
                .iter()
                .any(|cap| matches!(cap.property, CodecProperty::RemoteFx(_)))
        );

        let config = &["qoi:on"];
        let capabilities = client_codecs_capabilities(config).unwrap();
        assert!(
            capabilities
                .0
                .iter()
                .any(|cap| matches!(cap.property, CodecProperty::Qoi))
        );
    }
}
