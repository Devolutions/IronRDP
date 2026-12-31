import { afterEach, describe, expect, it, vi } from 'vitest';
import { mount, unmount } from 'svelte';
import { ScreenScale } from './enums/ScreenScale';
import IronRemoteDesktop from './iron-remote-desktop.svelte';
import type { RemoteDesktopModule } from './interfaces/RemoteDesktopModule';

/**
 * Regression test: a canvas resized right after the session became visible must not change the scale setting.
 *
 * The component applies the host's `scale` 150 ms after `setVisibility(true)`. A resize before that used to apply `fit`
 * and to store it as the setting, so a host that asked for `real` or `full` never got it.
 */

const FIRST_SCALING_MS = 150;

describe('scale setting', () => {
    let component: ReturnType<typeof mount> | null = null;

    afterEach(() => {
        if (component) {
            unmount(component);
            component = null;
        }
        vi.useRealTimers();
        document.body.innerHTML = '';
    });

    /** Connects a component with this setting, and returns what the session and the host can do with it. */
    async function connected(scale?: string) {
        let resized!: () => void;
        const session = {
            run: () => new Promise(() => {}),
            desktopSize: () => ({ width: 800, height: 600 }),
            supportsUnicodeKeyboardShortcuts: () => false,
        };
        const SessionBuilder = class {
            constructor() {
                return new Proxy(this, {
                    get: (_target, name: string) =>
                        name === 'connect'
                            ? () => Promise.resolve(session)
                            : (value: () => void) => {
                                  if (name === 'canvasResizedCallback') {
                                      resized = value;
                                  }
                              },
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
            props: { scale: scale as string, verbose: 'false', flexcenter: 'true', module },
        });
        await vi.waitFor(() => expect(ready).toHaveBeenCalledTimes(1));

        const ui = (ready.mock.calls[0][0] as CustomEvent).detail.irgUserInteraction;
        ui.setEnableClipboard(false);
        const config = ui
            .configBuilder()
            .withDestination('host:3389')
            .withProxyAddress('ws://proxy')
            .withAuthToken('token')
            .build();
        await ui.connect(config);

        const canvas = target.querySelector('canvas') as HTMLCanvasElement;
        return {
            ui,
            applied: () => /scale-(\w+)/.exec(target.querySelector('.screen-wrapper')!.className)?.[1],
            resizeCanvas: (width: number, height: number) => {
                canvas.width = width;
                canvas.height = height;
                resized();
            },
        };
    }

    // oracle: mutant scaling with a copy of the setting that starts as fit (the component before this change).
    it.each(['real', 'full', 'fit'])('stays %s when the canvas is resized before the first scaling', async (scale) => {
        const { ui, applied, resizeCanvas } = await connected(scale);
        vi.useFakeTimers();

        ui.setVisibility(true);
        vi.advanceTimersByTime(FIRST_SCALING_MS - 1);
        resizeCanvas(1920, 1080);
        await vi.advanceTimersByTimeAsync(1);
        expect(applied()).toBe(scale);

        resizeCanvas(1024, 768);
        await vi.advanceTimersByTimeAsync(0);
        expect(applied()).toBe(scale);
    });

    // oracle: mutant scaling with the setting the host gave at the start.
    it('follows setScale for later resizes', async () => {
        const { ui, applied, resizeCanvas } = await connected('real');
        vi.useFakeTimers();

        ui.setVisibility(true);
        await vi.advanceTimersByTimeAsync(FIRST_SCALING_MS);
        ui.setScale(ScreenScale.Full);
        resizeCanvas(1920, 1080);
        await vi.advanceTimersByTimeAsync(0);
        expect(applied()).toBe('full');
    });

    // oracle: mutant no fallback when the host sets no scale.
    it('fits the canvas when the host sets no scale', async () => {
        const { ui, applied, resizeCanvas } = await connected();
        vi.useFakeTimers();

        ui.setVisibility(true);
        resizeCanvas(1920, 1080);
        await vi.advanceTimersByTimeAsync(FIRST_SCALING_MS);
        expect(applied()).toBe('fit');
    });
});
