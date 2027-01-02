import wasm_init, {
    setup,
    DesktopSize,
    DeviceEvent,
    InputTransaction,
    SessionBuilder,
    ClipboardData,
    Extension,
    RdpFile,
} from '../../../crates/ironrdp-web/pkg/ironrdp_web';
import type { CredentialsRequirement } from '@devolutions/iron-remote-desktop';

export async function init(log_level: string) {
    await wasm_init();
    setup(log_level);
}

export { RdpFile };

export const Backend = {
    DesktopSize: DesktopSize,
    InputTransaction: InputTransaction,
    SessionBuilder: SessionBuilder,
    ClipboardData: ClipboardData,
    DeviceEvent: DeviceEvent,
};

// --- Pre-connection configuration extensions ---

export function preConnectionBlob(pcb: string): Extension {
    return new Extension('pcb', pcb);
}

export type VmConnectMode = 'enhanced' | 'basic';

export function vmConnect(vmId: string, mode: VmConnectMode = 'enhanced'): Extension {
    if (vmId.trim() === '') {
        throw new Error('vmconnect requires a VM ID');
    }

    const payload = mode === 'enhanced' ? `${vmId};EnhancedMode=1` : vmId;
    return new Extension('vmconnect', payload);
}

export function displayControl(enable: boolean): Extension {
    return new Extension('display_control', enable);
}

/**
 * Signs in with Microsoft Entra ID (RDS AAD Auth) instead of CredSSP.
 * The callback receives the nonce the server sent after the TLS handshake and returns the compact
 * JWS RDP assertion, or a promise of it; `signEntraAssertion` builds one.
 * The username and password are not needed, because the server takes the user from the access token.
 */
export function entraAssertion(sign: (serverNonce: string) => string | Promise<string>): Extension {
    return new Extension('entra_assertion', sign);
}

export { entraReqCnf, generateEntraPopKey, signEntraAssertion } from './entra';
export type { EntraAssertionParams } from './entra';

// An RDP session always asks for `'username-and-password'`.
export type { CredentialsRequirement };

/** Credentials for the RDP server account. */
export interface Credentials {
    username: string;
    password: string;
    /** Optional, for a local account. */
    domain?: string;
    /**
     * Optional KDC proxy URL that Kerberos goes through, the only way to pass it.
     * A proxy that authorizes a single realm can be set up here, once the user has entered the domain.
     */
    kdcProxyUrl?: string;
}

/**
 * Supplies the RDP account credentials; the session ignores the username, password, and server domain set on the configuration.
 * The callback runs once, before the connection opens, and the connection waits until its promise settles.
 * A rejection ends the connection.
 * While CredSSP is offered (the default), the callback is required, unless `entraAssertion` signs in.
 * Without CredSSP (`enableCredssp(false)` or `enableStandardRdpSecurity(true)`) and without a callback, the user signs in on the Windows logon screen.
 */
export function credentialsCallback(
    callback: (requirement: CredentialsRequirement) => Credentials | Promise<Credentials>,
): Extension {
    return new Extension('credentials_callback', callback);
}

/**
 * Take the audio as IMA ADPCM when the server offers it, a quarter of the bytes of PCM at the same rate.
 * It is lossy, so it is off by default.
 * The client decodes it: `audioPlayback` receives the same PCM messages either way.
 */
export function audioPlaybackAdpcm(enable: boolean): Extension {
    return new Extension('audio_playback_adpcm', enable);
}

/**
 * Receives the remote desktop's audio through the callback described in README.md, Audio playback.
 * Wave messages contain interleaved 16-bit little-endian PCM in a Uint8Array.
 * Volume messages contain normalized logarithmic protocol levels, not linear amplitude gains.
 * Close messages also precede initial format negotiation and renegotiation; later waves can follow.
 */
export function audioPlayback(callback: (message: unknown) => void): Extension {
    return new Extension('audio_playback', callback);
}

/**
 * Redirects a microphone (MS-RDPEAI) through the callback described in README.md, Microphone.
 * `callback` receives `{ type: 'open', sampleRate, channels }` when capture should start (or switch format),
 * and `{ type: 'close' }` when it should stop.
 * While open, push the captured audio with `audioInputData`.
 */
export function audioInput(callback: (message: unknown) => void): Extension {
    return new Extension('audio_input', callback);
}

/**
 * Captured audio for the server, as interleaved 16-bit PCM in the format of the last `open` message, for
 * `invokeExtension`.
 * Any length will do: it is sent in the packet size the server asked for.
 * Audio is dropped while no capture is open, and while the callback has not returned from the last `open` message.
 */
export function audioInputData(samples: Int16Array | Uint8Array): Extension {
    // The WASM side takes bytes; view an Int16Array's buffer rather than converting it element by element.
    const bytes =
        samples instanceof Uint8Array
            ? samples
            : new Uint8Array(samples.buffer, samples.byteOffset, samples.byteLength);
    return new Extension('audio_input_data', bytes);
}

/**
 * Redirects a camera through the callback described in README.md, Camera.
 * Start messages name the size and the format the server picked, `'mjpeg'` or `'h264'`; a stop message ends the capture.
 * The page then pushes one frame at a time with `cameraSample`.
 */
export function camera(callback: (message: unknown) => void): Extension {
    return new Extension('camera', callback);
}

/**
 * Also offer H.264 at every size, ahead of MJPEG, when the page can encode it.
 * The start message's `format` says which the server picked.
 */
export function cameraH264(enable: boolean): Extension {
    return new Extension('camera_h264', enable);
}

/** The camera's name on the remote desktop, in place of `Browser camera`. An empty name is ignored. */
export function cameraName(name: string): Extension {
    return new Extension('camera_name', name);
}

/**
 * One frame for `invokeExtension`, a JPEG or an H.264 access unit as the last start message said.
 * `invokeExtension` returns true when a frame went out and none is left held. It returns false when a frame is held
 * for the next request, when no stream is running (the frame is dropped), or when the server refused the frame and
 * got a Sample Error Response instead.
 * An MJPEG frame replaces any held frame; an H.264 frame queues behind them, since each depends on the ones before it.
 * Push H.264 access units in decode order, as the encoder emits them: the queue keeps that order.
 * When 30 frames are held and none is requested, the queue is dropped and the callback gets a stop and a new start.
 */
export function cameraSample(frame: Uint8Array): Extension {
    return new Extension('camera_sample', frame);
}

/**
 * For `invokeExtension`: how many frames to encode now, the pending requests no held frame answers plus one kept ready.
 * Ask before encoding an H.264 frame, because a dropped one spoils the picture until the next key frame.
 */
export function cameraWanted(): Extension {
    return new Extension('camera_wanted', null);
}

export function outboundMessageSizeLimit(limit: number): Extension {
    return new Extension('outbound_message_size_limit', limit);
}

export function enableCredssp(enable: boolean): Extension {
    return new Extension('enable_credssp', enable);
}

/**
 * Allow unencrypted Standard RDP Security over a trusted RDCleanPath transport.
 *
 * Enabling this disables TLS and CredSSP protocol negotiation. Use it only when
 * the WebSocket and proxy-to-server transports already provide the required
 * confidentiality and peer authentication.
 */
export function enableStandardRdpSecurity(enable: boolean): Extension {
    return new Extension('enable_standard_rdp_security', enable);
}

export function enableServerPointer(enable: boolean): Extension {
    return new Extension('enable_server_pointer', enable);
}

/**
 * Negotiate RDP bulk compression (MPPC 64K): the server compresses what it sends and the client decompresses it.
 * Fewer bytes cross the WebSocket and any proxy, for some CPU in the browser.
 *
 * Only display updates are decompressed.
 * A server may also compress static virtual channel data (clipboard, dynamic channels, device redirection), which then
 * reaches the channels undecoded.
 * A Windows 11 server compressed none of it in testing.
 */
export function enableCompression(enable: boolean): Extension {
    return new Extension('enable_compression', enable);
}

export function legacyGraphics(enable: boolean): Extension {
    return new Extension('legacy_graphics', enable);
}

/**
 * Offer H.264 (AVC420) on the graphics pipeline, decoded by the browser's WebCodecs `VideoDecoder`.
 * It is offered only when `VideoDecoder.isConfigSupported` accepts Constrained Baseline H.264, and never with
 * `legacyGraphics`.
 */
export function gfxH264(enable: boolean): Extension {
    return new Extension('gfx_h264', enable);
}

/**
 * The `performanceFlags` of the Extended Info Packet (MS-RDPBCGR 2.2.1.11.1.1.1), such as
 * 0x1 to leave out the wallpaper or 0x20 to leave out the cursor shadow on a slow link.
 * Without it the client sends DISABLE_FULLWINDOWDRAG, DISABLE_MENUANIMATIONS and ENABLE_FONT_SMOOTHING.
 */
export function performanceFlags(flags: number): Extension {
    return new Extension('performance_flags', flags);
}

/**
 * Ask the server to scale its user interface, in percent (100 to 500), as Windows'
 * display scale does on a high-density screen.
 * Pair it with a desktop size in device pixels.
 */
export function desktopScaleFactor(percent: number): Extension {
    return new Extension('desktop_scale_factor', percent);
}

/**
 * The session's color depth in bits per pixel.
 * Without it the client asks for 16, or 32 with `legacyGraphics`.
 */
export function colorDepth(bitsPerPixel: 15 | 16 | 24 | 32): Extension {
    return new Extension('color_depth', bitsPerPixel);
}

/** One monitor in desktop coordinates; `right` and `bottom` are inclusive. */
export interface MonitorRect {
    left: number;
    top: number;
    right: number;
    bottom: number;
    primary: boolean;
}

/**
 * Request a session spanning up to 16 monitors (MS-RDPBCGR 2.2.1.3.6).
 * Exactly one monitor must be primary at (0, 0), and the union must be between 200 and 32,766 pixels in each dimension.
 * A valid layout sets the requested desktop size to the monitor union, overriding any configured desktop size.
 * Invalid layouts are logged and ignored.
 */
export function monitorLayout(monitors: MonitorRect[]): Extension {
    return new Extension(
        'monitor_layout',
        monitors.flatMap((m) => [m.left, m.top, m.right, m.bottom, m.primary ? 1 : 0]),
    );
}

/** Reports the server's layout at startup and when it changes, exposing only the primary flag. */
export function monitorLayoutCallback(callback: (monitors: MonitorRect[]) => void): Extension {
    const unpack = (values: number[]) => {
        const monitors: MonitorRect[] = [];
        for (let i = 0; i + 4 < values.length; i += 5) {
            monitors.push({
                left: values[i],
                top: values[i + 1],
                right: values[i + 2],
                bottom: values[i + 3],
                primary: (values[i + 4] & 1) !== 0,
            });
        }
        callback(monitors);
    };
    return new Extension('monitor_layout_callback', unpack);
}

/**
 * The client name the server sees, in place of `ironrdp-web`: Windows shows it as the session's client name.
 * The protocol keeps the first 15 UTF-16 code units, so an emoji takes two. An empty name is ignored.
 */
export function clientName(name: string): Extension {
    return new Extension('client_name', name);
}

/**
 * The keyboard layout to ask for, as a Windows input locale identifier such as 0x409 (US) or 0x809 (UK).
 * Without it, or with 0, the server uses its default layout.
 */
export function keyboardLayout(layoutId: number): Extension {
    return new Extension('keyboard_layout', layoutId);
}

/** A program a RemoteApp session starts (MS-RDPERP 2.2.2.3.1 Client Execute PDU). */
export interface RemoteApp {
    /** The program's path, or `||alias` for a program the server publishes under that alias. */
    program: string;
    /** Its command line arguments, which the server may refuse to pass for an unpublished program. */
    arguments?: string;
    /** Its working directory. */
    workingDirectory?: string;
}

/**
 * Starts the session in RemoteApp mode (MS-RDPERP) with `app`.
 * The canvas shows only the windows of the programs the server runs, at their places on the server's desktop,
 * over black where no window is.
 * The server refuses the session when it does not support RemoteApp.
 * As with native clients, Windows reconnects a person to their RemoteApp session, with every program already open.
 */
export function remoteApp(app: RemoteApp): Extension {
    return new Extension('remote_app', { ...app });
}

/** A RemoteApp window a taskbar would show. */
export interface RemoteAppWindow {
    id: number;
    title: string;
    state: 'normal' | 'minimized' | 'maximized';
    /** Whether the server's active window is this one. */
    active: boolean;
}

/**
 * Reports the RemoteApp windows a taskbar would show, whenever they change.
 * A minimized window is not drawn, and comes back only through {@link railWindowCommand}.
 */
export function railWindowsCallback(callback: (windows: RemoteAppWindow[]) => void): Extension {
    return new Extension('rail_windows_callback', callback);
}

/** The server's answer to a RemoteApp launch (MS-RDPERP 2.2.2.3.2 Server Execute Result PDU). */
export interface RemoteAppExecuteResult {
    program: string;
    result: 'ok' | 'hookNotLoaded' | 'decodeFailed' | 'notInAllowList' | 'fileNotFound' | 'fail' | 'sessionLocked';
    /** The server's raw result code. */
    code: number;
}

/** Reports the server's answer to each RemoteApp launch. */
export function railExecuteResultCallback(callback: (result: RemoteAppExecuteResult) => void): Extension {
    return new Extension('rail_execute_result_callback', callback);
}

// --- Session extensions (pass to `Session.invokeExtension`) ---

/**
 * Stop (`false`) or resume (`true`) the server's display updates, as a desktop client does when its window
 * is minimized or restored.
 *
 * Call it on `visibilitychange`, for example.
 * Resuming repaints the whole desktop.
 * The call is ignored when the server does not support the Suppress Output PDU.
 */
export function displayUpdates(allow: boolean): Extension {
    return new Extension('display_updates', allow);
}

export type RemoteAppWindowCommand = 'activate' | 'restore' | 'minimize' | 'maximize' | 'close';

/**
 * Activates a RemoteApp window, or restores, minimizes, maximizes or closes it, as a taskbar does
 * (MS-RDPERP 2.2.2.6.1 Client Activate PDU and 2.2.2.6.3 Client System Command PDU).
 * Ignored outside RemoteApp mode.
 */
export function railWindowCommand(windowId: number, command: RemoteAppWindowCommand): Extension {
    return new Extension('rail_window_command', { windowId, command });
}

/** Starts another program in a RemoteApp session. Ignored outside RemoteApp mode. */
export function railExecute(app: RemoteApp): Extension {
    return new Extension('rail_execute', { ...app });
}

// --- Session statistics ---

/** Asks the session for its figures so far, through `invokeExtension`: see README.md, Session statistics. */
export function stats(): Extension {
    return new Extension('stats', null);
}

// --- RDCleanPath ---

export { RDCleanPathErrorCode } from './RDCleanPathErrorCode';

// --- File transfer (RDP-specific) ---

export { RdpFileTransferProvider } from './RdpFileTransferProvider';
export type {
    RdpFileTransferProviderOptions,
    TransferProgress,
    FileTransferError,
    DownloadHandle,
    UploadHandle,
    DroppedFile,
} from './RdpFileTransferProvider';
export type { FileInfo, FileContentsRequest, FileContentsResponse } from './FileTransfer';
export { FileContentsFlags } from './FileContentsFlags';

// --- Storage backends ---
// Re-export for consumers who want to configure the storageBackend
// option on RdpFileTransferProviderOptions, implement a custom backend,
// or construct a specific backend instance directly.
export type { FileStorageBackend, FileWriteHandle, StorageBackendPreference } from './storage';
export { BlobStorageBackend } from './storage';
export { OpfsStorageBackend } from './storage';
export { detectStorageBackend } from './storage';

// Re-export extension factories for advanced consumers who want to
// register callbacks or invoke file transfer operations directly.
export {
    filesAvailableCallback,
    fileContentsRequestCallback,
    fileContentsResponseCallback,
    lockCallback,
    unlockCallback,
    locksExpiredCallback,
    requestFileContents,
    submitFileContents,
    initiateFileCopy,
    printJobStreamCallbacks,
    PrinterDriverName,
    printerName,
    printerDeviceId,
    printerDriverName,
    printers,
    drives,
    driveRequestCallback,
    driveReply,
    addDrive,
    removeDrive,
} from './extensions';
export type { RedirectedDrive, DriveRequest, DriveReply, DriveFileInfo } from './extensions';
export type { PrintJobStreamCallbacks, RedirectedPrinter } from './extensions';
