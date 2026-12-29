/** The messages between the page and the worker that runs its sessions. Everything in them can be cloned. */

export type DeviceEventCall = [method: string, ...args: (number | boolean | string)[]];

export interface ClipboardEntry {
    mimeType: string;
    value: string | Uint8Array;
}

export interface ErrorParts {
    backtrace: string;
    kind: number;
    rdcleanpath?: { httpStatusCode?: number; wsaErrorCode?: number; tlsAlertCode?: number; errorCode?: number };
}

export interface Settings {
    /** Calls to the session builder that take one string, such as `['destination', 'host:3389']`. */
    strings: [method: string, value: string][];
    webSocketProtocols: string[];
    desktopSize?: { width: number; height: number };
    clipboard: boolean;
    forceClipboardUpdate: boolean;
    /** Functions among the values are `CallbackRef`s. */
    extensions: { ident: string; value: unknown }[];
}

/** Stands for a function of the page. */
export interface CallbackRef {
    $callback: number;
}

export type ToWorker =
    /** `canvas` comes with the first session only, because a page can hand a canvas over only once. */
    | { type: 'connect'; session: number; logLevel: string; canvas?: OffscreenCanvas; settings: Settings }
    | { type: 'input'; session: number; events: DeviceEventCall[] }
    | { type: 'releaseAllInputs'; session: number }
    | { type: 'synchronizeLockKeys'; session: number; locks: [boolean, boolean, boolean, boolean] }
    | { type: 'resize'; session: number; size: [number, number, number?, number?, number?] }
    | { type: 'paste'; session: number; request: number; entries: ClipboardEntry[] }
    | { type: 'invokeExtension'; session: number; ident: string; value: unknown }
    | { type: 'shutdown'; session: number }
    | { type: 'answer'; session: number; request: number; value?: unknown; error?: string };

export type FromWorker =
    /** Sent once, when the worker listens. What the page posts earlier may be lost. */
    | { type: 'ready' }
    | { type: 'connected'; session: number; desktopSize: { width: number; height: number } }
    /** `connect()` or `run()` failed, whichever is under way. */
    | { type: 'failed'; session: number; error: ErrorParts }
    | { type: 'ended'; session: number; reason: string }
    | { type: 'cursor'; session: number; args: [string, string | undefined, number | undefined, number | undefined] }
    | { type: 'remoteClipboard'; session: number; entries: ClipboardEntry[] }
    | { type: 'forceClipboardUpdate'; session: number }
    | { type: 'pasted'; session: number; request: number; error?: ErrorParts }
    /** With a `request`, the worker waits for an `answer`. */
    | { type: 'callback'; session: number; callback: number; args: unknown[]; request?: number }
    /** A running session gave the canvas another size. Its first one is the `desktopSize` of `connected`. */
    | { type: 'canvasSize'; width: number; height: number };

/** The extensions whose callback returns something that the session waits for. */
export const ANSWERED_CALLBACKS: ReadonlySet<string> = new Set(['credentials_callback', 'entra_assertion']);

/** The connect-time extensions a session in a worker takes. */
export const SUPPORTED_AT_CONNECT: ReadonlySet<string> = new Set([
    'pcb',
    'vmconnect',
    'display_control',
    'entra_assertion',
    'credentials_callback',
    'enable_credssp',
    'enable_standard_rdp_security',
    'enable_server_pointer',
    'enable_compression',
    'legacy_graphics',
    'gfx_h264',
    'outbound_message_size_limit',
    'performance_flags',
    'desktop_scale_factor',
    'color_depth',
    'monitor_layout',
    'monitor_layout_callback',
    'client_name',
    'keyboard_layout',
]);

/** The extensions `invokeExtension` takes there. None of them returns anything. */
export const SUPPORTED_IN_SESSION: ReadonlySet<string> = new Set(['display_updates']);

/**
 * Copies `value`, with `replace` applied to everything in it but the lists themselves.
 * Of a plain object that `replace` returns unchanged, the entries are copied in the same way.
 */
export function mapLeaves(value: unknown, replace: (leaf: unknown) => unknown): unknown {
    if (Array.isArray(value)) {
        return value.map((item) => mapLeaves(item, replace));
    }
    if (typeof value === 'object' && value !== null && Object.getPrototypeOf(value) === Object.prototype) {
        const whole = replace(value);
        return whole !== value
            ? whole
            : Object.fromEntries(Object.entries(value).map(([key, item]) => [key, mapLeaves(item, replace)]));
    }
    return replace(value);
}

export function isCallbackRef(value: unknown): value is CallbackRef {
    return typeof value === 'object' && value !== null && typeof (value as CallbackRef).$callback === 'number';
}
