import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { MonitorRect } from './main';

const captured = vi.hoisted(() => ({
    extensions: [] as Array<{ name: string; value: unknown }>,
}));

vi.mock('../../../crates/ironrdp-web/pkg/ironrdp_web', () => ({
    default: vi.fn(),
    setup: vi.fn(),
    DesktopSize: class {},
    DeviceEvent: class {},
    InputTransaction: class {},
    SessionBuilder: class {},
    ClipboardData: class {},
    RdpFile: class {},
    Extension: class {
        constructor(name: string, value: unknown) {
            captured.extensions.push({ name, value });
        }
    },
}));

import {
    addDrive,
    cameraH264,
    cameraSample,
    cameraWanted,
    monitorLayout,
    monitorLayoutCallback,
    railExecute,
    railExecuteResultCallback,
    railWindowCommand,
    railWindowsCallback,
    remoteApp,
    removeDrive,
    webAuthnCallback,
    webAuthnReply,
} from './main';

describe('monitor layout extensions', () => {
    beforeEach(() => {
        captured.extensions.length = 0;
    });

    it('round-trips monitor coordinates and primary status', () => {
        // oracle: spec MS-RDPBCGR §2.2.1.3.6.1 defines the coordinate order and primary flag.
        const monitors: MonitorRect[] = [
            { left: 0, top: 0, right: 799, bottom: 599, primary: true },
            { left: -800, top: 0, right: -1, bottom: 599, primary: false },
        ];
        const callback = vi.fn();

        monitorLayout(monitors);
        monitorLayoutCallback(callback);

        const request = captured.extensions[0];
        const response = captured.extensions[1];
        expect(request.name).toBe('monitor_layout');
        expect(request.value).toEqual([0, 0, 799, 599, 1, -800, 0, -1, 599, 0]);
        expect(response.name).toBe('monitor_layout_callback');
        if (typeof response.value !== 'function') {
            throw new Error('monitor callback extension must be a function');
        }
        response.value(request.value);
        expect(callback).toHaveBeenCalledWith(monitors);
    });

    it('exposes only the primary bit from server monitor flags', () => {
        // oracle: spec MS-RDPBCGR §2.2.1.3.6.1 defines 0x00000001 as the primary flag.
        const callback = vi.fn();
        monitorLayoutCallback(callback);
        const response = captured.extensions[0];
        if (typeof response.value !== 'function') {
            throw new Error('monitor callback extension must be a function');
        }
        response.value([0, 0, 799, 599, 0x80000001, -800, 0, -1, 599, 0x00000002]);
        expect(callback).toHaveBeenCalledWith([
            { left: 0, top: 0, right: 799, bottom: 599, primary: true },
            { left: -800, top: 0, right: -1, bottom: 599, primary: false },
        ]);
    });
});

describe('camera extensions', () => {
    beforeEach(() => {
        captured.extensions.length = 0;
    });

    it('send the names the session matches', () => {
        // oracle: reference crates/ironrdp-web/src/session.rs matches `camera_h264`, `camera_sample` and `camera_wanted`.
        const frame = new Uint8Array([0, 0, 0, 1]);

        cameraH264(true);
        cameraSample(frame);
        cameraWanted();

        expect(captured.extensions).toEqual([
            { name: 'camera_h264', value: true },
            { name: 'camera_sample', value: frame },
            { name: 'camera_wanted', value: null },
        ]);
    });
});

describe('RemoteApp extensions', () => {
    beforeEach(() => {
        captured.extensions.length = 0;
    });

    it('send the names and values the session matches', () => {
        // oracle: reference crates/ironrdp-web/src/session.rs matches `remote_app`, `rail_windows_callback`,
        // `rail_execute_result_callback`, `rail_window_command` and `rail_execute`, and crates/ironrdp-web/src/rail/mod.rs
        // reads `program`, `arguments`, `workingDirectory`, `windowId` and `command`.
        const onWindows = vi.fn();
        const onResult = vi.fn();
        const app = { program: '||notepad', arguments: 'readme.txt', workingDirectory: 'C:\\Users' };

        remoteApp(app);
        railWindowsCallback(onWindows);
        railExecuteResultCallback(onResult);
        railWindowCommand(42, 'minimize');
        railExecute({ program: 'calc.exe' });

        expect(captured.extensions).toEqual([
            { name: 'remote_app', value: app },
            { name: 'rail_windows_callback', value: onWindows },
            { name: 'rail_execute_result_callback', value: onResult },
            { name: 'rail_window_command', value: { windowId: 42, command: 'minimize' } },
            { name: 'rail_execute', value: { program: 'calc.exe' } },
        ]);
    });

    it('copy the program so a later change to the caller object is not sent', () => {
        // oracle: mutant the extension holding the caller's object instead of a copy.
        const app = { program: '||notepad' };

        remoteApp(app);
        app.program = '||calc';

        expect(captured.extensions[0].value).toEqual({ program: '||notepad' });
    });
});

describe('drive extensions', () => {
    beforeEach(() => {
        captured.extensions.length = 0;
    });

    it('send the names and shapes the session parses', () => {
        // oracle: mutant the extension names or payloads drifting from what crates/ironrdp-web/src/session.rs parses
        // (`add_drive` with `{ deviceId, name }`, `remove_drive` with `{ deviceId }`).
        addDrive({ deviceId: 1000, name: 'Thesis' });
        removeDrive(1000);

        expect(captured.extensions).toEqual([
            { name: 'add_drive', value: { deviceId: 1000, name: 'Thesis' } },
            { name: 'remove_drive', value: { deviceId: 1000 } },
        ]);
    });
});

describe('webauthn extensions', () => {
    beforeEach(() => {
        captured.extensions.length = 0;
    });

    it('send the names and shapes the session parses', () => {
        // oracle: mutant the extension names or payloads drifting from what crates/ironrdp-web/src/session.rs parses
        // (`webauthn_callback` with callback function, `webauthn_reply` with `{ channelId, data }`).
        const onEvent = () => {};
        const data = new Uint8Array([1, 2, 3]);

        webAuthnCallback(onEvent);
        webAuthnReply({ channelId: 7, data });

        expect(captured.extensions).toEqual([
            { name: 'webauthn_callback', value: onEvent },
            { name: 'webauthn_reply', value: { channelId: 7, data } },
        ]);
    });
});
