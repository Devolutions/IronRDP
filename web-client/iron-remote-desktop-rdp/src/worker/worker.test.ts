import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { FromWorker, ToWorker } from './messages';

/** What the fake WASM module was asked to do, and its one session. */
const wasm = vi.hoisted(() => ({
    calls: [] as unknown[][],
    extensions: new Map<string, unknown>(),
    callbacks: new Map<string, (...args: unknown[]) => unknown>(),
    connect: async (): Promise<void> => {},
    end: { resolve: (_reason: string) => {}, reject: (_error: unknown) => {} },
}));

vi.mock('../../../../crates/ironrdp-web/pkg/ironrdp_web', () => {
    const note =
        (name: string) =>
        (...args: unknown[]) =>
            void wasm.calls.push([name, ...args]);
    class ClipboardData {
        entries: [string, unknown][] = [];
        addText = (mime: string, text: string) => void this.entries.push([mime, text]);
        addBinary = (mime: string, bytes: Uint8Array) => void this.entries.push([mime, bytes]);
        items = () => this.entries.map(([mime, value]) => ({ mimeType: () => mime, value: () => value }));
    }
    class Session {
        desktopSize = () => ({ width: 1280, height: 800, free() {} });
        applyInputs = (transaction: { events: unknown[] }) => note('applyInputs')(transaction.events);
        releaseAllInputs = note('releaseAllInputs');
        synchronizeLockKeys = note('synchronizeLockKeys');
        resize = note('resize');
        shutdown = () => wasm.end.resolve('shut down');
        invokeExtension = (made: { ident: string; value: unknown }) => note('invokeExtension')(made.ident, made.value);
        onClipboardPaste = async (data: ClipboardData) => {
            if (data.entries.length === 0) {
                throw { backtrace: () => 'nothing to paste', kind: () => 3, rdcleanpathDetails: () => undefined };
            }
            note('paste')(data.entries);
        };
        run = () => {
            // As the real session, which gives the canvas its first size without calling back.
            Object.assign(wasm.extensions.get('offscreen_canvas') as object, { width: 1280, height: 800 });
            return new Promise((resolve, reject) => {
                wasm.end = { resolve: (reason) => resolve({ reason: () => reason }), reject };
            });
        };
    }
    class SessionBuilder {
        connect = async () => {
            await wasm.connect();
            return new Session();
        };
        extension = (made: { ident: string; value: unknown }) => void wasm.extensions.set(made.ident, made.value);
    }
    const strings = ['username', 'destination', 'serverDomain', 'password', 'proxyAddress', 'authToken'];
    for (const name of [...strings, 'webSocketProtocols', 'desktopSize', 'setCursorStyleCallbackContext']) {
        Object.assign(SessionBuilder.prototype, { [name]: note(name) });
    }
    const callbacks = ['setCursorStyleCallback', 'remoteClipboardChangedCallback', 'forceClipboardUpdateCallback'];
    for (const name of [...callbacks, 'canvasResizedCallback']) {
        Object.assign(SessionBuilder.prototype, {
            [name]: (callback: (...args: unknown[]) => unknown) => void wasm.callbacks.set(name, callback),
        });
    }
    return {
        default: vi.fn(async () => {}),
        setup: note('setup'),
        SessionBuilder,
        ClipboardData,
        DesktopSize: class {
            constructor(
                public width: number,
                public height: number,
            ) {}
        },
        DeviceEvent: {
            mouseMove: (x: number, y: number) => ['move', x, y],
            keyPressed: (code: number) => ['key', code],
        },
        InputTransaction: class {
            events: unknown[] = [];
            addEvent = (added: unknown) => void this.events.push(added);
        },
        Extension: class {
            constructor(
                public ident: string,
                public value: unknown,
            ) {}
        },
        RdpFile: class {},
    };
});

import { ClipboardData as PageClipboard } from '../../../../crates/ironrdp-web/pkg/ironrdp_web';
import { audioPlayback, credentialsCallback, displayUpdates, drives, gfxH264, monitorLayoutCallback } from '../main';
import { hostSessions, type WorkerScope } from './host';
import { workerBackend } from './page';

/** As in a browser, the canvas element shows a new size only some frames later. */
class FakeOffscreenCanvas {
    private size = { width: 0, height: 0 };
    constructor(private readonly element?: { width: number; height: number }) {}
    get width() {
        return this.size.width;
    }
    set width(value: number) {
        this.size.width = value;
        setTimeout(() => this.element && (this.element.width = value), 5);
    }
    get height() {
        return this.size.height;
    }
    set height(value: number) {
        this.size.height = value;
        setTimeout(() => this.element && (this.element.height = value), 5);
    }
}

/** A canvas element that can be handed over once, as a browser's. */
function pageCanvas() {
    let handedOver = false;
    const element = {
        width: 800,
        height: 600,
        transferControlToOffscreen() {
            if (handedOver) throw new DOMException('already transferred', 'InvalidStateError');
            handedOver = true;
            return new FakeOffscreenCanvas(element);
        },
    };
    return element as unknown as HTMLCanvasElement;
}

/** A worker in the test's own thread. Messages are cloned, but for the canvas, and arrive later. */
class FakeWorker {
    static all: FakeWorker[] = [];
    readonly received: ToWorker[] = [];
    terminated = false;
    onmessage?: (event: { data: FromWorker }) => void;
    onerror?: (event: { message: string }) => void;
    private readonly scope: WorkerScope = {
        onmessage: null,
        postMessage: (message) => {
            const data = structuredClone(message);
            queueMicrotask(() => this.terminated || this.onmessage?.({ data }));
        },
    };

    constructor() {
        FakeWorker.all.push(this);
        queueMicrotask(() => hostSessions(this.scope));
    }

    postMessage(message: ToWorker) {
        const canvas = message.type === 'connect' ? message.canvas : undefined;
        const data = { ...structuredClone({ ...message, canvas: undefined }), ...(canvas && { canvas }) } as ToWorker;
        this.received.push(data);
        queueMicrotask(() => this.scope.onmessage?.({ data } as MessageEvent<ToWorker>));
    }

    terminate() {
        this.terminated = true;
    }
}

/** A worker whose script is missing: The browser reports an event without a message. */
class SilentWorker {
    onerror?: (event: object) => void;

    constructor() {
        queueMicrotask(() => this.onerror?.({}));
    }

    terminate() {}
}

const newBackend = () => workerBackend(() => new FakeWorker() as unknown as Worker, { logLevel: 'WARN' });
type Backend = ReturnType<typeof newBackend>;

function builder(backend: Backend, canvas = pageCanvas()) {
    return new backend.SessionBuilder().destination('server:3389').renderCanvas(canvas);
}

const called = (name: string) => wasm.calls.filter(([first]) => first === name).map(([, ...args]) => args);

beforeEach(() => {
    wasm.calls.length = 0;
    wasm.extensions.clear();
    wasm.callbacks.clear();
    wasm.connect = async () => {};
    FakeWorker.all.length = 0;
    vi.stubGlobal('OffscreenCanvas', FakeOffscreenCanvas);
    // A browser can hold the page's frames back while only the worker draws.
    vi.stubGlobal('requestAnimationFrame', () => 0);
});

describe('a session in a worker', () => {
    // oracle: mutant losing a setting, the log level or the canvas on the way to the worker.
    it('gets the settings, the canvas and the log level of the page', async () => {
        const backend = newBackend();
        const session = await builder(backend)
            .webSocketProtocols(['rdp'])
            .desktopSize(new backend.DesktopSize(1024, 768))
            .extension(gfxH264(true))
            .connect();

        expect(called('setup')).toEqual([['WARN']]);
        expect(called('destination')).toEqual([['server:3389']]);
        expect(called('webSocketProtocols')).toEqual([[['rdp']]]);
        expect(called('desktopSize')[0][0]).toMatchObject({ width: 1024, height: 768 });
        expect(wasm.extensions.get('gfx_h264')).toBe(true);
        expect(wasm.extensions.get('offscreen_canvas')).toBeInstanceOf(FakeOffscreenCanvas);
        expect(session.desktopSize()).toMatchObject({ width: 1280, height: 800 });
    });

    // oracle: mutant changing the order of the events in a transaction.
    it('takes input in the order the page gives it', async () => {
        const backend = newBackend();
        const session = await builder(backend).connect();
        const transaction = new backend.InputTransaction();
        transaction.addEvent(backend.DeviceEvent.mouseMove(3, 4));
        transaction.addEvent(backend.DeviceEvent.keyPressed(0x1e));
        session.applyInputs(transaction);
        session.synchronizeLockKeys(false, true, false, false);
        session.resize(1600, 900, 125);
        session.releaseAllInputs();
        session.invokeExtension(displayUpdates(false));

        await vi.waitFor(() => expect(called('invokeExtension')).toEqual([['display_updates', false]]));
        const order = wasm.calls.map(([name]) => name).slice(-5);
        expect(order).toEqual(['applyInputs', 'synchronizeLockKeys', 'resize', 'releaseAllInputs', 'invokeExtension']);
        expect(called('applyInputs')).toEqual([
            [
                [
                    ['move', 3, 4],
                    ['key', 0x1e],
                ],
            ],
        ]);
        expect(called('resize')).toEqual([[1600, 900, 125, undefined, undefined]]);
    });

    it('reaches the page through the callbacks the page registered', async () => {
        const backend = newBackend();
        const context = { name: 'component' };
        const cursorContexts: unknown[] = [];
        const cursor = vi.fn(function (this: unknown, ..._args: unknown[]) {
            cursorContexts.push(this);
        });
        const clipboard = vi.fn();
        const monitors = vi.fn();
        await builder(backend)
            .setCursorStyleCallbackContext(context)
            .setCursorStyleCallback(cursor)
            .remoteClipboardChangedCallback((data) => clipboard(data.items().map((i) => [i.mimeType(), i.value()])))
            .extension(monitorLayoutCallback(monitors))
            .connect();

        wasm.callbacks.get('setCursorStyleCallback')!('url', 'data:x', 1, 2);
        const copied = new PageClipboard();
        copied.addText('text/plain', 'copied');
        wasm.callbacks.get('remoteClipboardChangedCallback')!(copied);
        (wasm.extensions.get('monitor_layout_callback') as (v: number[]) => void)([0, 0, 1279, 799, 1]);

        // oracle: mutant losing what a callback brings on the way to the page.
        await vi.waitFor(() => expect(monitors).toHaveBeenCalledOnce());
        expect(monitors).toHaveBeenCalledWith([{ left: 0, top: 0, right: 1279, bottom: 799, primary: true }]);
        expect(cursor).toHaveBeenCalledWith('url', 'data:x', 1, 2);
        expect(clipboard).toHaveBeenCalledWith([['text/plain', 'copied']]);
        // oracle: reference crates/ironrdp-web/src/session.rs, where a session on the page applies the cursor callback
        // to the registered context.
        expect(cursorContexts[0]).toBe(context);
    });

    // oracle: reference crates/ironrdp-web/src/credentials.rs, where a session on the page awaits the callback's
    // promise and fails when it is rejected.
    it('waits for the credentials the page gives, or for its refusal', async () => {
        const ask = async () => {
            const callback = wasm.extensions.get('credentials_callback') as (need: string) => Promise<unknown>;
            wasm.calls.push(['credentials', await callback('username-and-password')]);
        };
        wasm.connect = ask;
        const answer = vi.fn(async () => ({ username: 'alice', password: 'secret' }));
        await builder(newBackend()).extension(credentialsCallback(answer)).connect();
        expect(answer).toHaveBeenCalledWith('username-and-password');
        expect(called('credentials')).toEqual([[{ username: 'alice', password: 'secret' }]]);

        const refusal = builder(newBackend()).extension(credentialsCallback(() => Promise.reject('dismissed')));
        await expect(refusal.connect()).rejects.toSatisfy((e: { backtrace(): string }) =>
            /dismissed/.test(e.backtrace()),
        );
    });

    // oracle: reference crates/ironrdp-web/src/error.rs, whose errors give the page a kind and the proxy's details.
    it('reports a failed connection as the session on the page does', async () => {
        wasm.connect = () =>
            Promise.reject({
                backtrace: () => 'proxy refused',
                kind: () => 4,
                rdcleanpathDetails: () => ({ httpStatusCode: 403, errorCode: undefined, free() {} }),
            });
        const error = await builder(newBackend())
            .connect()
            .catch((e: unknown) => e as { backtrace(): string; kind(): number; rdcleanpathDetails(): unknown });
        const failed = error as { backtrace(): string; kind(): number; rdcleanpathDetails(): unknown };
        expect([failed.backtrace(), failed.kind()]).toEqual(['proxy refused', 4]);
        expect(failed.rdcleanpathDetails()).toMatchObject({ httpStatusCode: 403 });
    });

    // oracle: reference crates/ironrdp-web/src/session.rs, where `on_clipboard_paste` returns an error that it meets.
    it('settles a paste with what the session made of it', async () => {
        const backend = newBackend();
        const session = await builder(backend).connect();
        const data = new backend.ClipboardData();
        data.addText('text/plain', 'pasted');
        await session.onClipboardPaste(data);
        expect(called('paste')).toEqual([[[['text/plain', 'pasted']]]]);
        await expect(session.onClipboardPaste(new backend.ClipboardData())).rejects.toSatisfy(
            (e: { kind(): number }) => e.kind() === 3,
        );
    });

    it('ends when the page shuts it down, and the next one uses the same worker', async () => {
        const canvas = pageCanvas();
        const backend = newBackend();
        for (let round = 0; round < 2; round++) {
            const session = await builder(backend, canvas).connect();
            session.shutdown();
            // oracle: mutant losing the reason that a session ended with.
            expect((await session.run()).reason()).toBe('shut down');
        }
        // oracle: spec HTML §4.12.5, where `transferControlToOffscreen` throws on a canvas that was handed over
        // already, so that the next session needs the same worker.
        expect(FakeWorker.all).toHaveLength(1);
        const canvases = FakeWorker.all[0].received
            .filter((m) => m.type === 'connect')
            .map((m) => 'canvas' in m && !!m.canvas);
        expect(canvases).toEqual([true, false]);
    });

    it('tells the component of the first size and of each new one, once the canvas element has it', async () => {
        const canvas = pageCanvas();
        const seen: number[][] = [];
        await builder(newBackend(), canvas)
            .canvasResizedCallback(() => seen.push([canvas.width, canvas.height]))
            .connect();
        // oracle: mutant not telling the first size, which the canvas element can get after the component looked.
        await vi.waitFor(() => expect(seen).toEqual([[1280, 800]]));

        Object.assign(wasm.extensions.get('offscreen_canvas') as object, { width: 1920, height: 1080 });
        wasm.callbacks.get('canvasResizedCallback')!();
        // oracle: intent crates/ironrdp-web/INTENT.md §canvas-resized: the page is told once the canvas has the size.
        await vi.waitFor(() =>
            expect(seen).toEqual([
                [1280, 800],
                [1920, 1080],
            ]),
        );
    });
});

describe('a size that is gone before the canvas element had it', () => {
    // oracle: intent crates/ironrdp-web/INTENT.md §canvas-resized: the page lays the canvas out from the size it has.
    it('does not hold up the next one', async () => {
        const canvas = pageCanvas();
        const seen: number[][] = [];
        await builder(newBackend(), canvas)
            .canvasResizedCallback(() => seen.push([canvas.width, canvas.height]))
            .connect();
        await vi.waitFor(() => expect(seen).toHaveLength(1));

        const target = wasm.extensions.get('offscreen_canvas') as object;
        const resized = wasm.callbacks.get('canvasResizedCallback')!;
        Object.assign(target, { width: 1024, height: 768 });
        resized();
        Object.assign(target, { width: 1920, height: 1080 });
        resized();
        await vi.waitFor(() => expect(seen.at(-1)).toEqual([1920, 1080]));
    });
});

describe('what a session in a worker can not do', () => {
    // oracle: mutant connecting without what the page asked for.
    it('is refused by name before anything connects', async () => {
        const refused = builder(newBackend())
            .extension(audioPlayback(() => {}))
            .extension(drives([]));
        await expect(refused.connect()).rejects.toSatisfy((e: { backtrace(): string }) =>
            /does not support audio_playback, drives/.test(e.backtrace()),
        );
        expect(FakeWorker.all).toHaveLength(0);
    });
});

describe('a canvas that the page handed over itself', () => {
    // oracle: spec HTML §4.12.5, where `transferControlToOffscreen` throws on it.
    it('is refused', async () => {
        const backend = newBackend();
        const canvas = pageCanvas();
        canvas.transferControlToOffscreen();
        await expect(builder(backend, canvas).connect()).rejects.toSatisfy((e: { backtrace(): string }) =>
            /a new one is needed/.test(e.backtrace()),
        );
    });
});

describe('a worker that fails', () => {
    // oracle: mutant leaving the page waiting when the worker fails, or starting another worker for its lost canvas.
    it('ends its session and gives the canvas up', async () => {
        const canvas = pageCanvas();
        const backend = newBackend();
        const session = await builder(backend, canvas).connect();
        const end = session.run();
        FakeWorker.all[0].onerror!({ message: 'unreachable' });
        await expect(end).rejects.toSatisfy((e: { backtrace(): string }) => /unreachable/.test(e.backtrace()));
        await expect(builder(backend, canvas).connect()).rejects.toSatisfy((e: { backtrace(): string }) =>
            /a new one is needed/.test(e.backtrace()),
        );
        expect(FakeWorker.all).toHaveLength(1);
    });

    // oracle: mutant giving a canvas up that the failed worker never got.
    it('can be replaced while the page still has the canvas', async () => {
        const canvas = pageCanvas();
        let started = 0;
        const backend = workerBackend(
            () => (started++ === 0 ? new SilentWorker() : new FakeWorker()) as unknown as Worker,
        );
        await expect(builder(backend, canvas).connect()).rejects.toBeDefined();
        await expect(builder(backend, canvas).connect()).resolves.toBeDefined();
    });

    // oracle: mutant leaving connect() waiting for a worker that never starts.
    it('says so when its script did not load', async () => {
        const connecting = builder(workerBackend(() => new SilentWorker() as unknown as Worker)).connect();
        await expect(connecting).rejects.toSatisfy((e: { backtrace(): string }) => /did not load/.test(e.backtrace()));
    });

    // oracle: mutant leaving the worker running after dispose().
    it('is stopped by dispose, with its session', async () => {
        const backend = newBackend();
        const session = await builder(backend).connect();
        backend.dispose();
        await expect(session.run()).rejects.toSatisfy((e: { backtrace(): string }) => /disposed/.test(e.backtrace()));
        expect(FakeWorker.all[0].terminated).toBe(true);
    });
});
