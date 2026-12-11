const assert = require('node:assert/strict');
const { beforeEach, test } = require('node:test');

// An RDCleanPath response selecting Standard RDP Security and extended client data.
const extendedResponse = Buffer.from(
    '302ea00402020d3ea6150413030000130ed000000000000201080000000000a7023000a90b0c093132372e302e302e31',
    'hex',
);
const legacyResponse = Buffer.from(
    '302ea00402020d3ea6150413030000130ed000000000000200080000000000a7023000a90b0c093132372e302e302e31',
    'hex',
);
const sent = [];
let response;

global.HTMLCanvasElement = class HTMLCanvasElement {};
global.WebSocket = class WebSocket {
    constructor() {
        this.readyState = 1;
        this.listeners = new Map();
    }

    addEventListener(type, callback) {
        this.listeners.set(type, callback);
    }

    removeEventListener() {}
    close() {}

    send(data) {
        sent.push(data);
        if (sent.length === 1) {
            const reply = Uint8Array.from(response).buffer;
            queueMicrotask(() => this.listeners.get('message')(new MessageEvent('message', { data: reply })));
        } else {
            throw new Error('intercepted connection settings');
        }
    }
};

const { DesktopSize, Extension, SessionBuilder } = require('../../../target/ironrdp-web-tests/ironrdp_web.js');

beforeEach(() => {
    sent.length = 0;
    response = extendedResponse;
});

async function clientCore(t, extensions, desktopSize) {
    const builder = new SessionBuilder();
    t.after(() => builder.free());
    builder.destination('server:3389').free();
    builder.proxyAddress('wss://example.invalid').free();
    builder.authToken('test').free();
    builder.renderCanvas(new HTMLCanvasElement()).free();
    builder.setCursorStyleCallback(() => {}).free();
    builder.setCursorStyleCallbackContext(null).free();
    if (desktopSize) {
        builder.desktopSize(new DesktopSize(...desktopSize)).free();
    }
    builder.extension(new Extension('enable_standard_rdp_security', true)).free();
    for (const [name, value] of extensions) {
        builder.extension(new Extension(name, value)).free();
    }

    try {
        await builder.connect();
        assert.fail('expected the intercepted connection to fail');
    } catch (error) {
        if (typeof error.backtrace !== 'function') {
            throw error;
        }
        const message = error.backtrace();
        error.free();
        assert.match(message, /intercepted connection settings/);
    }

    assert.equal(sent.length, 2);
    const frame = Buffer.from(await sent[1].arrayBuffer());
    const key = frame.indexOf(Buffer.from('Duca'));
    assert.notEqual(key, -1, 'missing client GCC data');
    const offset = frame.indexOf(Buffer.from([0x01, 0xc0]), key + 4);
    assert.notEqual(offset, -1, 'missing TS_UD_CS_CORE');
    const length = frame.readUInt16LE(offset + 2);
    assert.ok(length >= 234, 'missing display scale fields');
    const core = frame.subarray(offset, offset + length);
    assert.equal(core.length, length);
    let monitorLayout = null;
    const channels = [];
    let monitorAttributes = null;
    for (let position = offset; position + 4 <= frame.length; ) {
        const type = frame.readUInt16LE(position);
        if (type < 0xc001 || 0xc00a < type) break;
        const blockLength = frame.readUInt16LE(position + 2);
        assert.ok(blockLength >= 4 && position + blockLength <= frame.length);
        if (type === 0xc003) {
            // oracle: spec MS-RDPBCGR §2.2.1.3.4 defines channelCount and the 12-byte CHANNEL_DEF entries.
            const block = frame.subarray(position, position + blockLength);
            const count = block.readUInt32LE(4);
            assert.equal(blockLength, 8 + count * 12);
            for (let i = 0; i < count; i++) {
                channels.push(block.subarray(8 + i * 12, 16 + i * 12).toString('latin1').split('\0')[0]);
            }
        }
        if (type === 0xc005) {
            const block = frame.subarray(position, position + blockLength);
            const count = block.readUInt32LE(8);
            assert.equal(blockLength, 12 + count * 20);
            monitorLayout = [];
            for (let i = 0; i < count; i++) {
                const start = 12 + i * 20;
                monitorLayout.push(
                    block.readInt32LE(start),
                    block.readInt32LE(start + 4),
                    block.readInt32LE(start + 8),
                    block.readInt32LE(start + 12),
                    block.readUInt32LE(start + 16),
                );
            }
        }
        if (type === 0xc008) {
            const block = frame.subarray(position, position + blockLength);
            const size = block.readUInt32LE(8);
            const count = block.readUInt32LE(12);
            assert.equal(size, 20);
            assert.equal(blockLength, 16 + count * size);
            monitorAttributes = [];
            for (let i = 0; i < count; i++) {
                const start = 16 + i * size;
                monitorAttributes.push([0, 4, 8, 12, 16].map((field) => block.readUInt32LE(start + field)));
            }
        }
        position += blockLength;
    }
    // oracle: spec MS-RDPBCGR §2.2.1.3.2 defines these fields and the 32-bpp flag.
    const highColorDepth = core.readUInt16LE(140);
    const wants32Bpp = (core.readUInt16LE(144) & 0x0002) !== 0;
    return {
        desktopWidth: core.readUInt16LE(8),
        desktopHeight: core.readUInt16LE(10),
        keyboardLayout: core.readUInt32LE(16),
        clientName: core.subarray(24, 56).toString('utf16le').split('\0')[0],
        desktopPhysicalSize: [core.readUInt32LE(216), core.readUInt32LE(220)],
        desktopScale: core.readUInt32LE(226),
        deviceScale: core.readUInt32LE(230),
        colorDepth: wants32Bpp ? 32 : highColorDepth,
        monitorLayout,
        channels,
        monitorAttributes,
    };
}

for (const [desktopScale, deviceScale] of [
    [100, 100],
    [125, 100],
    [140, 140],
    [175, 140],
    [180, 180],
    [500, 180],
]) {
    test(`desktop scale ${desktopScale} uses device scale ${deviceScale}`, { timeout: 5000 }, async (t) => {
        // oracle: regression #2421 reports inconsistent device-scale plateaus.
        // oracle: spec MS-RDPBCGR §2.2.1.3.2 defines the valid desktop-scale range.
        const core = await clientCore(t, [['desktop_scale_factor', desktopScale]]);
        assert.equal(core.desktopScale, desktopScale);
        assert.equal(core.deviceScale, deviceScale);
    });
}

for (const [desktopSize, desktopScale, physicalSize] of [
    [[1920, 1080], 100, [508, 286]],
    [[2400, 1350], 125, [508, 286]],
    [[1920, 1080], 125, [406, 229]],
    [[2560, 1440], 150, [452, 254]],
    [[3840, 2400], 300, [339, 212]],
]) {
    test(`desktop scale ${desktopScale} sends the physical size of ${desktopSize.join('x')}`, { timeout: 5000 }, async (t) => {
        // oracle: spec MS-RDPBCGR §2.2.1.3.2 ignores a physical size outside 10 to 10,000 mm.
        // oracle: reference Windows counts 96 pixels to the inch at 100%; the sizes are hand-derived
        // as pixels * 25.4 / (96 * scale / 100), rounded.
        // https://learn.microsoft.com/en-us/windows/win32/learnwin32/dpi-and-device-independent-pixels
        const core = await clientCore(t, [['desktop_scale_factor', desktopScale]], desktopSize);
        assert.deepEqual(core.desktopPhysicalSize, physicalSize);
        assert.equal(core.desktopScale, desktopScale);
    });
}

test('a monitor layout with a desktop scale sends the physical size and scale of each monitor', { timeout: 5000 }, async (t) => {
    // oracle: spec MS-RDPBCGR §2.2.1.3.10 sends one TS_MONITOR_ATTRIBUTES (§2.2.1.3.10.1) per monitor
    // of Client Monitor Data, in its order.
    // oracle: reference Windows counts 96 pixels to the inch at 100%; the sizes are hand-derived
    // as pixels * 25.4 / (96 * scale / 100), rounded.
    const layout = [0, 0, 2879, 1619, 1, 2880, 0, 4319, 2559, 0];
    const core = await clientCore(t, [
        ['monitor_layout', layout],
        ['desktop_scale_factor', 150],
    ]);
    assert.deepEqual(core.desktopPhysicalSize, [762, 452]);
    // physicalWidth, physicalHeight, orientation, desktopScaleFactor, deviceScaleFactor
    assert.deepEqual(core.monitorAttributes, [
        [508, 286, 0, 150, 140],
        [254, 452, 90, 150, 140],
    ]);
});

for (const [name, invalid] of [
    ['below the range', 99],
    ['above the range', 501],
    ['fractional', 125.5],
    ['NaN', NaN],
    ['infinite', Infinity],
    ['non-numeric', '150'],
]) {
    test(`${name} desktop scale leaves the previous setting unchanged`, { timeout: 5000 }, async (t) => {
        // oracle: regression #2421 specifies that invalid extensions are ignored.
        const core = await clientCore(t, [
            ['desktop_scale_factor', 125],
            ['desktop_scale_factor', invalid],
        ]);
        assert.equal(core.desktopScale, 125);
        assert.equal(core.deviceScale, 100);
    });
}

test('a valid monitor layout is advertised in client monitor data', { timeout: 5000 }, async (t) => {
    // oracle: spec MS-RDPBCGR §2.2.1.3.6.1 defines inclusive coordinates and primary flags.
    const layout = [0, 0, 799, 599, 1, -800, 0, -1, 599, 0];
    const core = await clientCore(t, [['monitor_layout', layout]]);
    assert.deepEqual(core.monitorLayout, layout);
});

test('monitor data is omitted when the server does not support extended client data', { timeout: 5000 }, async (t) => {
    // oracle: spec MS-RDPBCGR §2.2.1.3.6 forbids monitor data without extended-client-data support.
    response = legacyResponse;
    const core = await clientCore(t, [['monitor_layout', [0, 0, 799, 599, 1]]]);
    assert.equal(core.monitorLayout, null);
});

test('the requested desktop size covers the monitor layout', { timeout: 5000 }, async (t) => {
    // oracle: spec MS-RDPBCGR §2.2.1.3.2 and §2.2.1.3.6 describe the requested virtual desktop.
    const layout = [0, 0, 799, 599, 1, -800, 0, -1, 599, 0];
    const core = await clientCore(t, [['monitor_layout', layout]], [900, 700]);
    assert.deepEqual([core.desktopWidth, core.desktopHeight], [1600, 600]);
});

test('a session without a monitor layout keeps its configured desktop size', { timeout: 5000 }, async (t) => {
    // oracle: spec MS-RDPBCGR §2.2.1.3.2 defines the requested desktop dimensions.
    const core = await clientCore(t, [], [900, 700]);
    assert.equal(core.monitorLayout, null);
    assert.deepEqual([core.desktopWidth, core.desktopHeight], [900, 700]);
});

test('an invalid first layout does not change the configured desktop', { timeout: 5000 }, async (t) => {
    // oracle: mutant an invalid layout overwriting the configured desktop.
    const core = await clientCore(t, [['monitor_layout', []]], [900, 700]);
    assert.equal(core.monitorLayout, null);
    assert.deepEqual([core.desktopWidth, core.desktopHeight], [900, 700]);
});

test('the maximum number of monitors and desktop dimension are accepted', { timeout: 5000 }, async (t) => {
    // oracle: spec MS-RDPBCGR §2.2.1.3.6 permits 16 monitors and a desktop width of 32,766.
    const layout = Array.from({ length: 16 }, (_, i) => [
        i * 200,
        0,
        i === 15 ? 32765 : i * 200 + 199,
        199,
        i === 0 ? 1 : 0,
    ]).flat();
    const core = await clientCore(t, [['monitor_layout', layout]]);
    assert.deepEqual(core.monitorLayout, layout);
    assert.deepEqual([core.desktopWidth, core.desktopHeight], [32766, 200]);
});

test('unknown high monitor flag bits survive the JavaScript boundary', { timeout: 5000 }, async (t) => {
    // oracle: regression #217 preserves unknown flags in monitor definitions.
    const layout = [0, 0, 199, 199, 0x80000001];
    const core = await clientCore(t, [['monitor_layout', layout]]);
    assert.deepEqual(core.monitorLayout, layout);
});

for (const [name, invalid] of [
    ['null', null],
    ['undefined', undefined],
    ['non-callable iterator', { [Symbol.iterator]: 0 }],
    [
        'throwing iterator',
        {
            [Symbol.iterator]() {
                throw new Error('invalid iterator');
            },
        },
    ],
    ['empty', []],
    ['incomplete', [0, 0, 799, 599]],
    [
        'more than 16 monitors',
        Array.from({ length: 17 }, (_, i) => [i * 200, 0, i * 200 + 199, 199, i === 0 ? 1 : 0]).flat(),
    ],
    ['non-numeric coordinate', [0, 0, '799', 599, 1]],
    ['fractional coordinate', [0, 0, 799.5, 599, 1]],
    ['non-finite coordinate', [0, 0, Infinity, 599, 1]],
    ['out-of-range coordinate', [0, 0, 2147483648, 599, 1]],
    ['negative flags', [0, 0, 799, 599, -1]],
    ['out-of-range flags', [0, 0, 799, 599, 4294967296]],
    ['missing primary', [0, 0, 799, 599, 0]],
    ['multiple primaries', [0, 0, 799, 599, 1, 0, 0, 799, 599, 1]],
    ['primary away from the origin', [1, 0, 800, 599, 1]],
    ['inverted rectangle', [0, 0, 799, 599, 1, 100, 0, 99, 199, 0]],
    ['desktop too narrow', [0, 0, 198, 199, 1]],
    ['desktop too short', [0, 0, 199, 198, 1]],
    ['desktop too wide', [0, 0, 32766, 199, 1]],
    ['desktop too tall', [0, 0, 199, 32766, 1]],
    ['extreme desktop coordinates', [0, 0, 199, 199, 1, -2147483648, 0, -2147483449, 199, 0]],
]) {
    test(`${name} layout leaves the previous layout unchanged`, { timeout: 5000 }, async (t) => {
        // oracle: spec MS-RDPBCGR §2.2.1.3.6 and §2.2.1.3.6.1 define the layout bounds and fields.
        // oracle: mutant clearing a valid layout after an invalid extension.
        const layout = [0, 0, 799, 599, 1];
        const core = await clientCore(t, [
            ['monitor_layout', layout],
            ['monitor_layout', invalid],
        ]);
        assert.deepEqual(core.monitorLayout, layout);
    });
}

test('an oversized iterable is rejected without consuming it indefinitely', { timeout: 5000 }, async (t) => {
    // oracle: spec MS-RDPBCGR §2.2.1.3.6 limits the layout to 16 monitors.
    let consumed = 0;
    const invalid = {
        *[Symbol.iterator]() {
            while (true) {
                consumed++;
                if (consumed > 1000) throw new Error('monitor list was not bounded');
                yield 0;
            }
        },
    };
    const layout = [0, 0, 799, 599, 1];
    const core = await clientCore(t, [
        ['monitor_layout', layout],
        ['monitor_layout', invalid],
    ]);
    assert.deepEqual(core.monitorLayout, layout);
    // oracle: mutant unbounded iteration of layouts exceeding the protocol limit.
    assert.ok(consumed <= 1000);
});

for (const [legacy, expected] of [
    [false, 16],
    [true, 32],
]) {
    test(`default color depth is ${expected} with legacy graphics ${legacy}`, { timeout: 5000 }, async (t) => {
        // oracle: regression #2421 states the existing color-depth defaults.
        const core = await clientCore(t, [['legacy_graphics', legacy]]);
        assert.equal(core.colorDepth, expected);
    });
}

for (const [colorDepth, legacy] of [
    [15, true],
    [16, true],
    [24, true],
    [32, false],
]) {
    test(`color depth ${colorDepth} overrides the graphics default`, { timeout: 5000 }, async (t) => {
        // oracle: spec MS-RDPBCGR §2.2.1.3.2 defines the requested color-depth encodings.
        const core = await clientCore(t, [
            ['legacy_graphics', legacy],
            ['color_depth', colorDepth],
        ]);
        assert.equal(core.colorDepth, colorDepth);
    });
}

for (const [name, invalid] of [
    ['below the supported depths', 14],
    ['unsupported', 17],
    ['fractional', 24.5],
    ['NaN', NaN],
    ['non-numeric', '32'],
]) {
    test(`${name} color depth leaves the previous setting unchanged`, { timeout: 5000 }, async (t) => {
        // oracle: regression #2421 specifies that invalid extensions are ignored.
        const core = await clientCore(t, [
            ['color_depth', 24],
            ['color_depth', invalid],
        ]);
        assert.equal(core.colorDepth, 24);
    });
}

test('the keyboard layout is sent in client core data', { timeout: 5000 }, async (t) => {
    // oracle: spec MS-RDPBCGR §2.2.1.3.2 defines keyboardLayout.
    const core = await clientCore(t, [['keyboard_layout', 0x409]]);
    assert.equal(core.keyboardLayout, 0x409);
});

for (const [name, invalid] of [
    ['negative', -1],
    ['fractional', 1033.5],
    ['NaN', NaN],
    ['out-of-range', 4294967296],
    ['non-numeric', '1033'],
]) {
    test(`${name} keyboard layout leaves the previous setting unchanged`, { timeout: 5000 }, async (t) => {
        // oracle: regression #2424 specifies that invalid extensions are ignored.
        const core = await clientCore(t, [
            ['keyboard_layout', 0x809],
            ['keyboard_layout', invalid],
        ]);
        assert.equal(core.keyboardLayout, 0x809);
    });
}

test('the client name is sent in client core data', { timeout: 5000 }, async (t) => {
    // oracle: spec MS-RDPBCGR §2.2.1.3.2 defines clientName.
    const core = await clientCore(t, [['client_name', 'workstation-7']]);
    assert.equal(core.clientName, 'workstation-7');
});

test('an empty client name leaves the previous name unchanged', { timeout: 5000 }, async (t) => {
    // oracle: regression #2424 specifies that an empty name keeps the current one.
    const core = await clientCore(t, [
        ['client_name', 'workstation-7'],
        ['client_name', ''],
    ]);
    assert.equal(core.clientName, 'workstation-7');
});

test('a RemoteApp session asks for the RAIL channel', { timeout: 5000 }, async (t) => {
    // oracle: spec MS-RDPERP §3.2.5.1.1 has the client announce the static virtual channel named RAIL (§2.2.2).
    const core = await clientCore(t, [['remote_app', { program: '||notepad' }]]);
    assert.ok(core.channels.map((name) => name.toUpperCase()).includes('RAIL'), `channels: ${core.channels}`);
});

test('a desktop session asks for no RAIL channel', { timeout: 5000 }, async (t) => {
    // oracle: mutant a desktop session asking for the RAIL channel.
    const core = await clientCore(t, []);
    assert.ok(!core.channels.map((name) => name.toUpperCase()).includes('RAIL'), `channels: ${core.channels}`);
});

for (const [name, invalid] of [
    ['without a program', {}],
    ['with an empty program', { program: '' }],
    ['with a non-string program', { program: 7 }],
    ['that is not an object', 'notepad.exe'],
]) {
    test(`a RemoteApp ${name} fails the connection before asking for credentials`, { timeout: 5000 }, async (t) => {
        // oracle: spec MS-RDPERP §2.2.2.3.1 requires ExeOrFile; a rejected value is reported, not ignored.
        // oracle: mutant asking the user for credentials the connection then refuses for its RemoteApp program.
        let prompts = 0;
        const builder = new SessionBuilder();
        t.after(() => builder.free());
        builder
            .extension(
                new Extension('credentials_callback', () => {
                    prompts += 1;
                    return { username: 'user', password: 'password' };
                }),
            )
            .free();
        builder.destination('server:3389').free();
        builder.proxyAddress('wss://example.invalid').free();
        builder.authToken('test').free();
        builder.renderCanvas(new HTMLCanvasElement()).free();
        builder.setCursorStyleCallback(() => {}).free();
        builder.setCursorStyleCallbackContext(null).free();
        builder.extension(new Extension('remote_app', invalid)).free();

        try {
            await builder.connect();
            assert.fail('expected the connection to fail');
        } catch (error) {
            if (typeof error.backtrace !== 'function') {
                throw error;
            }
            const message = error.backtrace();
            error.free();
            assert.match(message, /invalid remote_app extension/);
        }
        assert.equal(prompts, 0);
        assert.equal(sent.length, 0);
    });
}
