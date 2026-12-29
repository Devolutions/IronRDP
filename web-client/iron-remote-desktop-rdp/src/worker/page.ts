/** The page's side: a backend for the web component whose sessions run in a worker. */

import type {
    ClipboardData,
    ClipboardItem,
    DesktopSize,
    DeviceEvent,
    InputTransaction,
    IronError,
    RDCleanPathDetails,
    Session,
    SessionBuilder,
    SessionTerminationInfo,
} from '@devolutions/iron-remote-desktop';
import { extensionParts, wasmIsOnlyInWorkers } from '../extension';
import {
    mapLeaves,
    SUPPORTED_AT_CONNECT,
    SUPPORTED_IN_SESSION,
    type ClipboardEntry,
    type DeviceEventCall,
    type ErrorParts,
    type FromWorker,
    type Settings,
    type ToWorker,
} from './messages';

type CursorCallback = Parameters<SessionBuilder['setCursorStyleCallback']>[0];
type LogLevel = 'OFF' | 'ERROR' | 'WARN' | 'INFO' | 'DEBUG' | 'TRACE';

/** How often to look whether the page's canvas has the size it has in the worker. */
const SIZE_WAIT_MS = 10;

export interface WorkerBackendOptions {
    /** Defaults to `INFO`. */
    logLevel?: LogLevel;
}

/**
 * A backend for `iron-remote-desktop` that runs each session in a worker, so that decoding and drawing do not hold up the page.
 * Use it as the component's `module` instead of `Backend`, without calling `init`; see README.md, Running in a worker.
 *
 * `createWorker` starts the package's `worker.js`. It is called once for each canvas, whose later sessions use the same worker.
 */
export function workerBackend(createWorker: () => Worker, options: WorkerBackendOptions = {}) {
    wasmIsOnlyInWorkers();
    const logLevel = options.logLevel ?? 'INFO';
    const hosts = new Map<HTMLCanvasElement, SessionHost>();

    function hostOf(canvas: HTMLCanvasElement): SessionHost {
        let host = hosts.get(canvas);
        if (host?.broken === true && host.transferred) {
            throw canvasIsGone('its worker ended');
        }
        if (!host || host.broken) {
            host = new SessionHost(canvas, createWorker(), logLevel);
            hosts.set(canvas, host);
        }
        return host;
    }

    return {
        DesktopSize: PlainDesktopSize,
        DeviceEvent: deviceEvents,
        InputTransaction: PlainInputTransaction,
        ClipboardData: PlainClipboardData,
        SessionBuilder: class extends WorkerSessionBuilder {
            constructor() {
                super(hostOf);
            }
        },
        /** Ends the workers and any session in them. Their canvases can not be used again. */
        dispose(): void {
            hosts.forEach((host) => host.stop('the backend was disposed of'));
        },
    };
}

class PlainDesktopSize implements DesktopSize {
    constructor(
        public width: number,
        public height: number,
    ) {}
}

class PlainDeviceEvent {
    constructor(readonly call: DeviceEventCall) {}
}

const event = (...call: DeviceEventCall) => new PlainDeviceEvent(call) as unknown as DeviceEvent;

const deviceEvents = {
    mouseButtonPressed: (button: number) => event('mouseButtonPressed', button),
    mouseButtonReleased: (button: number) => event('mouseButtonReleased', button),
    mouseMove: (x: number, y: number) => event('mouseMove', x, y),
    wheelRotations: (vertical: boolean, amount: number, unit: number) =>
        event('wheelRotations', vertical, amount, unit),
    keyPressed: (scancode: number) => event('keyPressed', scancode),
    keyReleased: (scancode: number) => event('keyReleased', scancode),
    unicodePressed: (unicode: string) => event('unicodePressed', unicode),
    unicodeReleased: (unicode: string) => event('unicodeReleased', unicode),
};

class PlainInputTransaction implements InputTransaction {
    readonly events: DeviceEventCall[] = [];

    addEvent(added: DeviceEvent): void {
        this.events.push((added as unknown as PlainDeviceEvent).call);
    }
}

class PlainClipboardItem implements ClipboardItem {
    constructor(private readonly entry: ClipboardEntry) {}

    mimeType(): string {
        return this.entry.mimeType;
    }

    value(): string | Uint8Array {
        return this.entry.value;
    }
}

class PlainClipboardData implements ClipboardData {
    constructor(readonly entries: ClipboardEntry[] = []) {}

    addText(mimeType: string, text: string): void {
        this.entries.push({ mimeType, value: text });
    }

    addBinary(mimeType: string, binary: Uint8Array): void {
        this.entries.push({ mimeType, value: binary });
    }

    items(): ClipboardItem[] {
        return this.entries.map((entry) => new PlainClipboardItem(entry));
    }

    isEmpty(): boolean {
        return this.entries.length === 0;
    }
}

class WorkerSessionError implements IronError {
    constructor(private readonly parts: ErrorParts) {}

    backtrace = () => this.parts.backtrace;
    kind = () => this.parts.kind as ReturnType<IronError['kind']>;
    rdcleanpathDetails = (): RDCleanPathDetails | undefined => this.parts.rdcleanpath;
}

const sessionError = (backtrace: string) => new WorkerSessionError({ backtrace, kind: 0 });

/** What the page registered for one session. */
interface PageCallbacks {
    cursor?: CursorCallback;
    cursorContext?: unknown;
    remoteClipboard?: (data: ClipboardData) => void;
    forceClipboardUpdate?: () => void;
    canvasResized?: () => void;
    functions: ((...args: unknown[]) => unknown)[];
}

class WorkerSessionBuilder implements SessionBuilder {
    private readonly strings: [string, string][] = [];
    private readonly extensions: { ident: string; value: unknown }[] = [];
    private readonly callbacks: PageCallbacks = { functions: [] };
    private protocols: string[] = [];
    private size?: { width: number; height: number };
    private canvas?: HTMLCanvasElement;

    constructor(private readonly hostOf: (canvas: HTMLCanvasElement) => SessionHost) {}

    private string(method: string, value: string): this {
        this.strings.push([method, value]);
        return this;
    }

    username = (username: string) => this.string('username', username);
    destination = (destination: string) => this.string('destination', destination);
    serverDomain = (domain: string) => this.string('serverDomain', domain);
    password = (password: string) => this.string('password', password);
    proxyAddress = (address: string) => this.string('proxyAddress', address);
    authToken = (token: string) => this.string('authToken', token);

    webSocketProtocols(protocols: string[]): this {
        this.protocols = protocols;
        return this;
    }

    desktopSize({ width, height }: DesktopSize): this {
        this.size = { width, height };
        return this;
    }

    renderCanvas(canvas: HTMLCanvasElement): this {
        this.canvas = canvas;
        return this;
    }

    setCursorStyleCallback(callback: CursorCallback): this {
        this.callbacks.cursor = callback;
        return this;
    }

    setCursorStyleCallbackContext(context: unknown): this {
        this.callbacks.cursorContext = context;
        return this;
    }

    remoteClipboardChangedCallback(callback: (data: ClipboardData) => void): this {
        this.callbacks.remoteClipboard = callback;
        return this;
    }

    forceClipboardUpdateCallback(callback: () => void): this {
        this.callbacks.forceClipboardUpdate = callback;
        return this;
    }

    canvasResizedCallback(callback: () => void): this {
        this.callbacks.canvasResized = callback;
        return this;
    }

    extension(made: unknown): this {
        const parts = extensionParts(made);
        if (!parts) {
            throw sessionError('not an extension of this package');
        }
        this.extensions.push(parts);
        return this;
    }

    async connect(): Promise<Session> {
        const unsupported = this.extensions.filter(({ ident }) => !SUPPORTED_AT_CONNECT.has(ident));
        if (unsupported.length > 0) {
            const names = unsupported.map(({ ident }) => ident).join(', ');
            throw sessionError(`a session in a worker does not support ${names}`);
        }
        if (!this.canvas) {
            throw sessionError('render_canvas missing');
        }
        const { functions } = this.callbacks;
        const settings: Settings = {
            strings: this.strings,
            webSocketProtocols: this.protocols,
            desktopSize: this.size,
            clipboard: this.callbacks.remoteClipboard !== undefined,
            forceClipboardUpdate: this.callbacks.forceClipboardUpdate !== undefined,
            extensions: this.extensions.map(({ ident, value }) => ({
                ident,
                value: mapLeaves(value, (leaf) =>
                    typeof leaf === 'function'
                        ? { $callback: functions.push(leaf as (...args: unknown[]) => unknown) - 1 }
                        : leaf,
                ),
            })),
        };
        return await this.hostOf(this.canvas).connect(settings, this.callbacks);
    }
}

type Settle<T> = { resolve: (value: T) => void; reject: (reason: unknown) => void };

/** One session as the page sees it. The worker's messages about it arrive at `receive`. */
class WorkerSession implements Session {
    private size: DesktopSize = new PlainDesktopSize(0, 0);
    private readonly pastes = new Map<number, Settle<void>>();
    private nextRequest = 1;
    private readonly connecting: Settle<Session>;
    readonly connected: Promise<Session>;
    private readonly ending: Settle<SessionTerminationInfo>;
    private readonly end: Promise<SessionTerminationInfo>;

    constructor(
        private readonly id: number,
        readonly callbacks: PageCallbacks,
        private readonly post: (message: ToWorker) => void,
    ) {
        [this.connected, this.connecting] = promise<Session>();
        [this.end, this.ending] = promise<SessionTerminationInfo>();
        // Each is reported where it is awaited, and a session that never connected has nobody waiting for its end.
        this.connected.catch(() => {});
        this.end.catch(() => {});
    }

    receive(message: FromWorker & { session: number }): void {
        const { callbacks } = this;
        switch (message.type) {
            case 'connected':
                this.size = new PlainDesktopSize(message.desktopSize.width, message.desktopSize.height);
                this.connecting.resolve(this);
                break;
            case 'failed':
                this.fail(message.error);
                break;
            case 'ended':
                this.ending.resolve({ reason: () => message.reason });
                break;
            case 'cursor':
                callbacks.cursor?.call(callbacks.cursorContext, ...message.args);
                break;
            case 'remoteClipboard':
                callbacks.remoteClipboard?.(new PlainClipboardData(message.entries));
                break;
            case 'forceClipboardUpdate':
                callbacks.forceClipboardUpdate?.();
                break;
            case 'pasted': {
                const paste = this.pastes.get(message.request);
                this.pastes.delete(message.request);
                if (message.error) {
                    paste?.reject(new WorkerSessionError(message.error));
                } else {
                    paste?.resolve();
                }
                break;
            }
            case 'callback':
                void this.call(message);
                break;
        }
    }

    private async call({ callback, args, request }: FromWorker & { type: 'callback' }): Promise<void> {
        const session = this.id;
        try {
            const value: unknown = await this.callbacks.functions[callback](...args);
            if (request !== undefined) {
                this.post({ type: 'answer', session, request, value });
            }
        } catch (error) {
            if (request === undefined) {
                throw error;
            }
            this.post({ type: 'answer', session, request, error: String(error) });
        }
    }

    /** Ends whatever the page still waits for. */
    fail(parts: ErrorParts): void {
        const error = new WorkerSessionError(parts);
        this.connecting.reject(error);
        this.ending.reject(error);
        this.pastes.forEach(({ reject }) => reject(error));
        this.pastes.clear();
    }

    run(): Promise<SessionTerminationInfo> {
        return this.end;
    }

    desktopSize(): DesktopSize {
        return this.size;
    }

    applyInputs(transaction: InputTransaction): void {
        this.post({ type: 'input', session: this.id, events: (transaction as PlainInputTransaction).events });
    }

    releaseAllInputs(): void {
        this.post({ type: 'releaseAllInputs', session: this.id });
    }

    synchronizeLockKeys(scrollLock: boolean, numLock: boolean, capsLock: boolean, kanaLock: boolean): void {
        this.post({
            type: 'synchronizeLockKeys',
            session: this.id,
            locks: [scrollLock, numLock, capsLock, kanaLock],
        });
    }

    shutdown(): void {
        this.post({ type: 'shutdown', session: this.id });
    }

    onClipboardPaste(data: ClipboardData): Promise<void> {
        const request = this.nextRequest++;
        const [pasted, settle] = promise<void>();
        this.pastes.set(request, settle);
        this.post({ type: 'paste', session: this.id, request, entries: (data as PlainClipboardData).entries });
        return pasted;
    }

    resize(
        width: number,
        height: number,
        scaleFactor?: number | null,
        physicalWidth?: number | null,
        physicalHeight?: number | null,
    ): void {
        this.post({
            type: 'resize',
            session: this.id,
            size: [width, height, scaleFactor ?? undefined, physicalWidth ?? undefined, physicalHeight ?? undefined],
        });
    }

    supportsUnicodeKeyboardShortcuts(): boolean {
        // As the RDP session says itself: only scancodes work in key combinations.
        return false;
    }

    invokeExtension(made: unknown): unknown {
        const parts = extensionParts(made);
        if (!parts || !SUPPORTED_IN_SESSION.has(parts.ident)) {
            throw sessionError(`a session in a worker does not support ${parts?.ident ?? 'this extension'}`);
        }
        this.post({ type: 'invokeExtension', session: this.id, ...parts });
        return null;
    }
}

/** The worker of one canvas. */
class SessionHost {
    /** Set once the worker failed or was stopped. */
    broken = false;
    /** Set once the worker has the canvas, which then can not be drawn on without it. */
    transferred = false;
    private readonly sessions = new Map<number, WorkerSession>();
    private nextSession = 1;
    private sizeTimer?: ReturnType<typeof setTimeout>;
    private readonly ready: Promise<void>;
    /** Rejects `ready`, for a worker that never got that far. */
    private readonly abandon: (reason: unknown) => void;

    constructor(
        private readonly canvas: HTMLCanvasElement,
        private readonly worker: Worker,
        private readonly logLevel: LogLevel,
    ) {
        const [ready, { resolve, reject }] = promise<void>();
        this.ready = ready;
        ready.catch(() => {});
        worker.onmessage = ({ data }: MessageEvent<FromWorker>) => {
            if (data.type === 'ready') {
                resolve();
            } else if (data.type === 'canvasSize') {
                this.whenCanvasHas(data.width, data.height);
            } else {
                this.sessions.get(data.session)?.receive(data);
                if (data.type === 'connected') {
                    this.whenCanvasHas(data.desktopSize.width, data.desktopSize.height);
                } else if (data.type === 'ended' || data.type === 'failed') {
                    clearTimeout(this.sizeTimer);
                    this.sessions.delete(data.session);
                }
            }
        };
        worker.onerror = (event) => {
            // A WASM panic ends up here too, and leaves the module unusable.
            // The event has no message when the worker's script could not be loaded.
            const { message } = event as { message?: string };
            this.stop(`the session's worker failed: ${message ?? 'its script did not load'}`);
        };
        this.abandon = reject;
    }

    stop(reason: string): void {
        const error: ErrorParts = { backtrace: reason, kind: 0 };
        this.broken = true;
        clearTimeout(this.sizeTimer);
        this.worker.terminate();
        this.abandon(new WorkerSessionError(error));
        this.sessions.forEach((session) => session.fail(error));
        this.sessions.clear();
    }

    async connect(settings: Settings, callbacks: PageCallbacks): Promise<Session> {
        await this.ready;
        const canvas = this.transferred ? undefined : handOver(this.canvas);
        this.transferred = true;
        const id = this.nextSession++;
        const session = new WorkerSession(id, callbacks, (message) => this.worker.postMessage(message));
        this.sessions.set(id, session);
        this.worker.postMessage(
            { type: 'connect', session: id, logLevel: this.logLevel, canvas, settings } satisfies ToWorker,
            canvas ? [canvas] : [],
        );
        return await session.connected;
    }

    /**
     * Tells the sessions' pages of a new size once the canvas element has it, which is a few frames later.
     *
     * It waits with timers, because the browser can hold the page's animation frames back for a second or more while
     * only the worker draws. A newer size replaces the one waited for, which the element may never have had.
     */
    private whenCanvasHas(width: number, height: number): void {
        clearTimeout(this.sizeTimer);
        if (this.canvas.width === width && this.canvas.height === height) {
            this.sessions.forEach(({ callbacks }) => callbacks.canvasResized?.());
        } else {
            this.sizeTimer = setTimeout(() => this.whenCanvasHas(width, height), SIZE_WAIT_MS);
        }
    }
}

/** A page can hand a canvas over only once. */
const canvasIsGone = (reason: string) =>
    sessionError(`the canvas can not be handed to a worker, a new one is needed: ${reason}`);

function handOver(canvas: HTMLCanvasElement): OffscreenCanvas {
    try {
        return canvas.transferControlToOffscreen();
    } catch (error) {
        throw canvasIsGone(String(error));
    }
}

function promise<T>(): [Promise<T>, Settle<T>] {
    let settle!: Settle<T>;
    const made = new Promise<T>((resolve, reject) => {
        settle = { resolve, reject };
    });
    return [made, settle];
}
