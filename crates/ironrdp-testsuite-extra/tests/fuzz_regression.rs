//! Replays of the fuzzing regressions whose oracles need Extra dependencies, such as a media engine that runs on the
//! system clock.

macro_rules! replay {
    ($oracle:ident) => {{
        const REGRESSION_DATA_FOLDER: &str = concat!(
            env!("CARGO_MANIFEST_DIR"),
            concat!("/test_data/fuzz_regression/", stringify!($oracle))
        );

        for entry in std::fs::read_dir(REGRESSION_DATA_FOLDER).unwrap() {
            let entry = entry.unwrap();
            println!("Check {}", entry.path().display());
            let test_case = std::fs::read(entry.path()).unwrap();
            ironrdp_fuzzing::oracles::$oracle(&test_case);
        }
    }};
}

// `seed-playback.bin` plays a renderer's PCM audio and H.264 video, ends the video a second time after another frame,
// then initializes the renderer again with video only.
// `seed-replaced-renderer.bin` acquires the handle of an initialized renderer again.
// `seed-limits.bin` maps, acquires and places past the processor's and the handler's limits, then reopens the channel.
// `seed-failed-renderer-mapping.bin` maps a handle without a source, then releases the playing renderer with that handle
// while a renderer whose initialization failed still has it, and initializes that one again.
// `seed-channels.bin` plays a renderer on one opening of the channel while another opening with the same renderer closes
// and reopens.
// `seed-reinitialized.bin` initializes a renderer again after starting it at another rate and volume.
// `seed-uninitialized.bin` sends playback requests to a renderer before its first initialization, after a failed one, and
// while one waits for its stream.
// `seed-flush-counts.bin` flushes a playing renderer without a count, with one count each, then with both.
// `seed-reinitializing.bin` initializes a playing renderer again and polls before and after its stream reports.
// The seeds were made for these bugs: a stream end counted twice, an audio stream kept playing after an initialization
// without audio, a replaced renderer's streams kept playing, the streams of a previous initialization still counted as
// ended, a mapping without a source dropped while a renderer whose initialization failed had its handle, the clock, rate
// and volume of a previous initialization kept by the next, playback requests passed for a renderer without a
// successful initialization, a flush without a count answered, and a renderer's previous playback reported while it
// initializes again.
// oracle: reference Windows App MsMmrDVCPlugin.dll 1.0.2610.26004 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Renderers and streams and §Playback, through the assertions of the mmr_handler_process oracle
// oracle: mutant mapping without a source refused within the limit; mapping refused within the limit; mapping taken past the limit
#[test]
fn check_mmr_handler_process() {
    replay!(mmr_handler_process);
}
