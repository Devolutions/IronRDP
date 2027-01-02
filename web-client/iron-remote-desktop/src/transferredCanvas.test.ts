import { afterEach, describe, expect, it, vi } from 'vitest';
import { mount, unmount } from 'svelte';
import IronRemoteDesktop from './iron-remote-desktop.svelte';
import type { RemoteDesktopModule } from './interfaces/RemoteDesktopModule';

describe('a canvas that the backend handed over to a worker', () => {
    let component: ReturnType<typeof mount> | null = null;

    afterEach(() => {
        if (component) {
            unmount(component);
            component = null;
        }
        document.body.innerHTML = '';
    });

    /** Connects with a canvas whose size can no longer be set, because of `error`. */
    async function connect(error: Error) {
        const session = {
            run: () => new Promise(() => {}),
            desktopSize: () => ({ width: 1280, height: 800 }),
            supportsUnicodeKeyboardShortcuts: () => false,
        };
        const SessionBuilder = class {
            constructor() {
                return new Proxy(this, {
                    get: (_target, name: string) => (name === 'connect' ? () => Promise.resolve(session) : () => {}),
                });
            }
        };
        const module = {
            SessionBuilder,
            DesktopSize: class {},
            InputTransaction: class {},
            ClipboardData: class {},
            DeviceEvent: {},
        } as unknown as RemoteDesktopModule;

        const target = document.createElement('div');
        document.body.appendChild(target);
        const ready = vi.fn();
        target.addEventListener('ready', ready);
        component = mount(IronRemoteDesktop, {
            target,
            props: { scale: 'real', verbose: 'false', flexcenter: 'true', module },
        });
        await vi.waitFor(() => expect(ready).toHaveBeenCalledTimes(1));

        const refuse = () => {
            throw error;
        };
        const canvas = target.querySelector('canvas') as HTMLCanvasElement;
        Object.defineProperty(canvas, 'width', { get: () => 1280, set: refuse });
        Object.defineProperty(canvas, 'height', { get: () => 800, set: refuse });

        const ui = (ready.mock.calls[0][0] as CustomEvent).detail.irgUserInteraction;
        ui.setEnableClipboard(false);
        const config = ui
            .configBuilder()
            .withDestination('host:3389')
            .withProxyAddress('ws://proxy')
            .withAuthToken('token')
            .build();
        return ui.connect(config);
    }

    // oracle: spec HTML §4.12.5: setting the width or height of a canvas in placeholder mode throws an
    // InvalidStateError.
    it('does not stop the component from connecting', async () => {
        const refusal = new DOMException(
            'Cannot resize canvas after call to transferControlToOffscreen()',
            'InvalidStateError',
        );
        await expect(connect(refusal)).resolves.toBeDefined();
    });
});
