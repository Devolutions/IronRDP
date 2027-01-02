const assert = require('node:assert/strict');
const { beforeEach, test } = require('node:test');

let sockets = 0;

// The names a worker has. There is no `window` and no `HTMLCanvasElement`.
global.OffscreenCanvas = class OffscreenCanvas {};
// A closed socket stops connect() before the RDP handshake, once the builder has accepted its settings.
global.WebSocket = class WebSocket {
    constructor() {
        sockets += 1;
        this.readyState = 3;
    }

    addEventListener() {}
    removeEventListener() {}
    close() {}
};

const { Extension, SessionBuilder } = require('../../../target/ironrdp-web-tests/ironrdp_web.js');

beforeEach(() => {
    sockets = 0;
});

function builder(t, canvas) {
    const b = new SessionBuilder();
    t.after(() => b.free());
    b.destination('server:3389').free();
    b.proxyAddress('wss://example.invalid').free();
    b.authToken('test').free();
    b.setCursorStyleCallback(() => {}).free();
    b.setCursorStyleCallbackContext(null).free();
    b.extension(new Extension('enable_standard_rdp_security', true)).free();
    b.extension(new Extension('offscreen_canvas', canvas)).free();
    return b;
}

test('an offscreen canvas stands in for the canvas element', async (t) => {
    // oracle: regression #2960, a session that took no other canvas than a canvas element.
    await assert.rejects(builder(t, new OffscreenCanvas()).connect());
    assert.equal(sockets, 1);
});

test('anything else is refused, even with a canvas element to draw on', async (t) => {
    // oracle: mutant that takes any object, and one that ignores the value and draws on the element.
    const b = builder(t, {});
    b.renderCanvas({}).free();
    await assert.rejects(b.connect(), (error) => {
        assert.match(error.backtrace(), /offscreen_canvas extension must be an OffscreenCanvas/);
        return true;
    });
    assert.equal(sockets, 0);
});
