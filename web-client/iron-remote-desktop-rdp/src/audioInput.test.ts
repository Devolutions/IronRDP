import { describe, it, expect, vi } from 'vitest';

// The real Extension lives in the WASM package; a plain stand-in shows what reaches it.
vi.mock('../../../crates/ironrdp-web/pkg/ironrdp_web', () => ({
    default: () => Promise.resolve(),
    setup: () => {},
    DesktopSize: class {},
    DeviceEvent: class {},
    InputTransaction: class {},
    SessionBuilder: class {},
    ClipboardData: class {},
    RdpFile: class {},
    Extension: class {
        constructor(
            public ident: string,
            public value: unknown,
        ) {}
    },
}));

const { audioInput, audioInputData } = await import('./main');

describe('audio input extensions', () => {
    // oracle: reference crates/ironrdp-web/src/session.rs matches `audio_input` and `audio_input_data`
    it('registers the callback under audio_input', () => {
        const callback = () => {};
        expect(audioInput(callback)).toEqual({ ident: 'audio_input', value: callback });
    });

    // oracle: reference crates/ironrdp-web/src/session.rs (`audio_input_data` takes little-endian bytes)
    // oracle: mutant the samples copied instead of viewed
    it('passes the bytes of an Int16Array, little-endian, without converting samples', () => {
        const samples = new Int16Array([0x0102, -2, 32767]);
        const ext = audioInputData(samples) as unknown as { ident: string; value: Uint8Array };
        expect(ext.ident).toBe('audio_input_data');
        expect(ext.value).toBeInstanceOf(Uint8Array);
        expect(Array.from(ext.value)).toEqual([0x02, 0x01, 0xfe, 0xff, 0xff, 0x7f]);
        expect(ext.value.buffer).toBe(samples.buffer);
    });

    // oracle: mutant the whole buffer sent for a view into it
    it('respects the offset of a view into a larger buffer', () => {
        const all = new Int16Array([1, 2, 3, 4]);
        const ext = audioInputData(all.subarray(2)) as unknown as { value: Uint8Array };
        expect(Array.from(ext.value)).toEqual([3, 0, 4, 0]);
    });

    // oracle: mutant bytes converted as if they were samples
    it('passes a Uint8Array as is', () => {
        const bytes = new Uint8Array([1, 2, 3, 4]);
        expect((audioInputData(bytes) as unknown as { value: Uint8Array }).value).toBe(bytes);
    });
});
