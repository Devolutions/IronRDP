const assert = require('node:assert/strict');
const { beforeEach, test } = require('node:test');

const events = [];

// A closed socket stops connect() before the RDP handshake, so a test sees whether the session got as far as
// opening the WebSocket, and in which order it asked for credentials.
global.HTMLCanvasElement = class HTMLCanvasElement {};
global.WebSocket = class WebSocket {
    constructor() {
        events.push('websocket');
        this.readyState = 3;
    }

    addEventListener() {}
    removeEventListener() {}
    close() {}
};

const { Extension, SessionBuilder } = require('../../../target/ironrdp-web-tests/ironrdp_web.js');

beforeEach(() => {
    events.length = 0;
});

function builder(t, extensions) {
    const b = new SessionBuilder();
    t.after(() => b.free());
    b.destination('server:3389').free();
    b.proxyAddress('wss://example.invalid').free();
    b.authToken('test').free();
    b.renderCanvas(new HTMLCanvasElement()).free();
    b.setCursorStyleCallback(() => {}).free();
    b.setCursorStyleCallbackContext(null).free();
    for (const [name, value] of extensions) {
        b.extension(new Extension(name, value)).free();
    }
    return b;
}

// IronErrorKind.LogonFailure in web-client/iron-remote-desktop/src/interfaces/Error.ts.
const LOGON_FAILURE = 2;

async function rejection(b) {
    try {
        await b.connect();
    } catch (error) {
        if (typeof error.backtrace !== 'function') {
            throw error;
        }
        try {
            return { message: error.backtrace(), kind: error.kind() };
        } finally {
            error.free();
        }
    }
    assert.fail('expected connect() to reject');
}

test('CredSSP without a credentials callback rejects before opening the WebSocket', async (t) => {
    // oracle: mutant connecting with empty credentials, which the server rejects only after the CredSSP exchange.
    const b = builder(t, []);
    b.username('user').free();
    b.password('password').free();
    b.serverDomain('CONTOSO').free();

    assert.match((await rejection(b)).message, /credentials_callback/);
    assert.deepEqual(events, []);
});

test('a credentials_callback extension that is not a function is ignored', async (t) => {
    // oracle: mutant taking the object as credentials, which turns a misuse into a logon with whatever it holds.
    const b = builder(t, [['credentials_callback', { username: 'alice', password: 'secret' }]]);

    assert.match((await rejection(b)).message, /CredSSP requires the credentials_callback extension/);
    assert.deepEqual(events, []);
});

test('the credentials callback is asked once, for a username and password, before the WebSocket opens', async (t) => {
    // oracle: mutant asking after the connection opened, or asking again, which shows the user a second prompt.
    const requirements = [];
    const b = builder(t, [
        [
            'credentials_callback',
            async (requirement) => {
                requirements.push(requirement);
                events.push('prompt');
                return { username: 'alice', password: 'secret', domain: 'CONTOSO' };
            },
        ],
    ]);

    assert.match((await rejection(b)).message, /WebSocket is `Closed`/);
    assert.deepEqual(requirements, ['username-and-password']);
    assert.deepEqual(events, ['prompt', 'websocket']);
});

for (const [name, callback] of [
    [
        'a rejected',
        async () => {
            throw new Error('dismissed');
        },
    ],
    [
        'a throwing',
        () => {
            throw new Error('dismissed');
        },
    ],
]) {
    test(`${name} credentials callback ends connect() as a logon failure without opening the WebSocket`, async (t) => {
        // oracle: mutant connecting with empty credentials after the user dismissed the prompt, or reporting it as another kind of failure.
        const b = builder(t, [['credentials_callback', callback]]);

        const { message, kind } = await rejection(b);
        assert.match(message, /dismissed/);
        assert.equal(kind, LOGON_FAILURE);
        assert.deepEqual(events, []);
    });
}

test('with neither CredSSP nor a callback, the session connects for the Windows logon screen', async (t) => {
    // oracle: mutant requiring a credentials callback whenever Entra ID is off, which blocks signing in on the logon screen.
    const b = builder(t, [['enable_credssp', false]]);

    assert.match((await rejection(b)).message, /WebSocket is `Closed`/);
    assert.deepEqual(events, ['websocket']);
});

test('VMConnect without CredSSP rejects before asking for credentials', async (t) => {
    // oracle: mutant asking the user for credentials the connection then refuses, as the VMConnect connector requires CredSSP.
    const b = builder(t, [
        ['enable_credssp', false],
        ['vmconnect', '00000000-0000-0000-0000-000000000000'],
        [
            'credentials_callback',
            () => {
                events.push('prompt');
                return { username: 'alice', password: 'secret' };
            },
        ],
    ]);

    assert.match((await rejection(b)).message, /VMConnect requires CredSSP/);
    assert.deepEqual(events, []);
});
