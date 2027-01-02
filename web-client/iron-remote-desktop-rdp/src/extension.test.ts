import { beforeEach, describe, expect, it, vi } from 'vitest';

vi.mock('../../../crates/ironrdp-web/pkg/ironrdp_web', () => ({
    default: async () => {},
    setup: () => {},
    DesktopSize: class {},
    DeviceEvent: class {},
    InputTransaction: class {},
    SessionBuilder: class {},
    ClipboardData: class {},
    RdpFile: class {},
    Extension: class {
        constructor(
            readonly ident: string,
            readonly value: unknown,
        ) {}
    },
}));

describe('the extensions of a page with both backends', () => {
    beforeEach(() => vi.resetModules());

    async function load() {
        const { Extension } = await import('../../../crates/ironrdp-web/pkg/ironrdp_web');
        const main = await import('./main');
        const { extensionParts } = await import('./extension');
        return { Extension, extensionParts, ...main };
    }

    const noWorker = () => {
        throw new Error('no session connects here');
    };

    // oracle: mutant in which the backend set up last decides for the whole page.
    it.each(['init first', 'workerBackend first'])('serve both, with %s', async (order) => {
        const { Extension, extensionParts, init, workerBackend, gfxH264 } = await load();
        if (order === 'init first') {
            await init('OFF');
            workerBackend(noWorker);
        } else {
            workerBackend(noWorker);
            await init('OFF');
        }

        const made = gfxH264(true);
        expect(made, 'for Backend').toBeInstanceOf(Extension);
        expect(extensionParts(made), 'for workerBackend').toEqual({ ident: 'gfx_h264', value: true });
    });

    // oracle: mutant making a WASM object on a page that loads no WASM.
    it('need no WASM on a page with only workers', async () => {
        const { Extension, extensionParts, workerBackend, gfxH264 } = await load();
        workerBackend(noWorker);

        const made = gfxH264(true);
        expect(made).not.toBeInstanceOf(Extension);
        expect(extensionParts(made)).toEqual({ ident: 'gfx_h264', value: true });
    });
});
