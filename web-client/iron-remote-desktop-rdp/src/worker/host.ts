/** The worker's side: runs the sessions the page asks for, on the canvas the page handed over. */

import type { DesktopSize } from '@devolutions/iron-remote-desktop';
import wasmInit, * as wasm from '../../../../crates/ironrdp-web/pkg/ironrdp_web';
import {
    ANSWERED_CALLBACKS,
    isCallbackRef,
    mapLeaves,
    type ClipboardEntry,
    type ErrorParts,
    type FromWorker,
    type Settings,
    type ToWorker,
} from './messages';

/** The part of a worker's global scope the host uses. */
export interface WorkerScope {
    postMessage(message: FromWorker): void;
    onmessage: ((event: MessageEvent<ToWorker>) => void) | null;
}

type Answer = { resolve: (value: unknown) => void; reject: (reason: unknown) => void };

// UNTESTED: This has to work with the real WASM module, which the tests replace with a fake.
// A wrong method name or a value that can not be cloned fails only in a browser, and methods called by name are not
// checked by the compiler either.
// When changing it, run a session in a worker in Chrome and in Firefox: connect, type, resize, paste and connect again.
/** Runs in the worker. Call it once, before the page's first message can arrive. */
export function hostSessions(scope: WorkerScope = self as unknown as WorkerScope): void {
    const sessions = new Map<number, wasm.Session>();
    const answers = new Map<number, Answer>();
    let nextRequest = 1;
    let ready: Promise<void> | undefined;
    let canvas: OffscreenCanvas | undefined;

    const post = (message: FromWorker) => scope.postMessage(message);

    function load(logLevel: string): Promise<void> {
        ready ??= wasmInit().then(() => wasm.setup(logLevel));
        return ready;
    }

    /** A function for the session that calls the page's. */
    function pageCallback(session: number, callback: number, answered: boolean) {
        return (...args: unknown[]): unknown => {
            if (!answered) {
                post({ type: 'callback', session, callback, args });
                return undefined;
            }
            const request = nextRequest++;
            return new Promise((resolve, reject) => {
                answers.set(request, { resolve, reject });
                post({ type: 'callback', session, callback, args, request });
            });
        };
    }

    function builder(session: number, target: OffscreenCanvas, settings: Settings): wasm.SessionBuilder {
        const made = new wasm.SessionBuilder();
        for (const [method, value] of settings.strings) {
            (made[method as 'destination'] as (value: string) => unknown).call(made, value);
        }
        made.webSocketProtocols(settings.webSocketProtocols);
        if (settings.desktopSize) {
            made.desktopSize(new wasm.DesktopSize(settings.desktopSize.width, settings.desktopSize.height));
        }
        made.setCursorStyleCallbackContext(null);
        made.setCursorStyleCallback((...args: [string, string?, number?, number?]) =>
            post({ type: 'cursor', session, args: [args[0], args[1], args[2], args[3]] }),
        );
        made.canvasResizedCallback(() => post({ type: 'canvasSize', width: target.width, height: target.height }));
        if (settings.clipboard) {
            made.remoteClipboardChangedCallback((data: wasm.ClipboardData) =>
                post({ type: 'remoteClipboard', session, entries: clipboardEntries(data) }),
            );
        }
        if (settings.forceClipboardUpdate) {
            made.forceClipboardUpdateCallback(() => post({ type: 'forceClipboardUpdate', session }));
        }
        for (const { ident, value } of settings.extensions) {
            const revived = mapLeaves(value, (leaf) =>
                isCallbackRef(leaf) ? pageCallback(session, leaf.$callback, ANSWERED_CALLBACKS.has(ident)) : leaf,
            );
            made.extension(new wasm.Extension(ident, revived));
        }
        made.extension(new wasm.Extension('offscreen_canvas', target));
        return made;
    }

    async function connect(message: ToWorker & { type: 'connect' }): Promise<void> {
        const { session: id, settings } = message;
        try {
            if (message.canvas) {
                canvas = message.canvas;
            }
            if (!canvas) {
                throw new Error('the worker has no canvas');
            }
            await load(message.logLevel);
            const session = await builder(id, canvas, settings).connect();
            sessions.set(id, session);
            const { width, height }: DesktopSize = session.desktopSize();
            post({ type: 'connected', session: id, desktopSize: { width, height } });
            const end = await session.run();
            post({ type: 'ended', session: id, reason: end.reason() });
        } catch (error) {
            post({ type: 'failed', session: id, error: errorParts(error) });
        } finally {
            sessions.delete(id);
        }
    }

    async function paste(session: wasm.Session, message: ToWorker & { type: 'paste' }): Promise<void> {
        const { session: id, request } = message;
        try {
            await session.onClipboardPaste(clipboardData(message.entries));
            post({ type: 'pasted', session: id, request });
        } catch (error) {
            post({ type: 'pasted', session: id, request, error: errorParts(error) });
        }
    }

    scope.onmessage = ({ data: message }) => {
        if (message.type === 'connect') {
            void connect(message);
            return;
        }
        if (message.type === 'answer') {
            const answer = answers.get(message.request);
            answers.delete(message.request);
            if (message.error === undefined) {
                answer?.resolve(message.value);
            } else {
                answer?.reject(new Error(message.error));
            }
            return;
        }
        // A message can cross the end of its session.
        const session = sessions.get(message.session);
        if (!session) {
            if (message.type === 'paste') {
                post({ type: 'pasted', session: message.session, request: message.request });
            }
            return;
        }
        try {
            switch (message.type) {
                case 'input': {
                    const transaction = new wasm.InputTransaction();
                    for (const [method, ...args] of message.events) {
                        const make = wasm.DeviceEvent[method as 'mouseMove'] as (
                            ...args: unknown[]
                        ) => wasm.DeviceEvent;
                        transaction.addEvent(make(...args));
                    }
                    session.applyInputs(transaction);
                    break;
                }
                case 'releaseAllInputs':
                    session.releaseAllInputs();
                    break;
                case 'synchronizeLockKeys':
                    session.synchronizeLockKeys(...message.locks);
                    break;
                case 'resize':
                    session.resize(...message.size);
                    break;
                case 'paste':
                    void paste(session, message);
                    break;
                case 'invokeExtension':
                    session.invokeExtension(new wasm.Extension(message.ident, message.value));
                    break;
                case 'shutdown':
                    session.shutdown();
                    break;
            }
        } catch (error) {
            // The page's call has returned already, and `run` reports why a session ended.
            console.warn(`${message.type} failed: ${errorParts(error).backtrace}`);
        }
    };
    post({ type: 'ready' });
}

function clipboardEntries(data: wasm.ClipboardData): ClipboardEntry[] {
    return data.items().map((item) => ({ mimeType: item.mimeType(), value: item.value() }));
}

function clipboardData(entries: ClipboardEntry[]): wasm.ClipboardData {
    const data = new wasm.ClipboardData();
    for (const { mimeType, value } of entries) {
        if (typeof value === 'string') {
            data.addText(mimeType, value);
        } else {
            data.addBinary(mimeType, value);
        }
    }
    return data;
}

function errorParts(error: unknown): ErrorParts {
    if (typeof error === 'object' && error !== null && 'backtrace' in error && 'kind' in error) {
        const { backtrace, kind, rdcleanpathDetails } = error as wasm.IronError;
        const details = rdcleanpathDetails.call(error);
        return {
            backtrace: backtrace.call(error),
            kind: kind.call(error),
            rdcleanpath: details && {
                httpStatusCode: details.httpStatusCode,
                wsaErrorCode: details.wsaErrorCode,
                tlsAlertCode: details.tlsAlertCode,
                errorCode: details.errorCode,
            },
        };
    }
    return { backtrace: String(error), kind: 0 };
}
