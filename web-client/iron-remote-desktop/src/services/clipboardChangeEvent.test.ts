import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { RemoteDesktopService } from './remote-desktop.service';
import { ClipboardService } from './clipboard.service';
import type { RemoteDesktopModule } from '../interfaces/RemoteDesktopModule';

/**
 * Reading the clipboard and comparing a large image blocks the page, so where the browser has the `clipboardchange`
 * event, monitoring reads only after it.
 */

const module = {
    ClipboardData: class {
        addText() {}
        addBinary() {}
        isEmpty() {
            return false;
        }
    },
} as unknown as RemoteDesktopModule;

// A browser clipboard that holds one PNG image and has the `clipboardchange` event.
class FakeClipboard extends EventTarget {
    onclipboardchange = null;
    write = vi.fn();
    image = new Uint8Array([1, 2, 3]);
    read = vi.fn(async () => {
        const image = this.image;
        return [{ types: ['image/png'], getType: async () => ({ arrayBuffer: async () => image.slice().buffer }) }];
    });

    copy(...bytes: number[]) {
        this.image = new Uint8Array(bytes);
        this.dispatchEvent(new Event('clipboardchange'));
    }
}

const rounds = () => vi.advanceTimersByTimeAsync(500);

describe('clipboard monitoring with the clipboardchange event', () => {
    let browser: FakeClipboard;
    let sent: ReturnType<typeof vi.fn>;

    async function started() {
        const service = new RemoteDesktopService(module);
        sent = vi.spyOn(service, 'onClipboardChanged').mockResolvedValue() as unknown as typeof sent;
        const clipboard = new ClipboardService(service, module);
        await clipboard.initClipboard();
        service.sessionStartedObservable.publish(null);
        return { service, clipboard };
    }

    beforeEach(() => {
        vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] });
        vi.spyOn(document, 'hasFocus').mockReturnValue(true);
        vi.spyOn(console, 'error').mockImplementation(() => {});
        vi.stubGlobal('isSecureContext', true);
        browser = new FakeClipboard();
        vi.stubGlobal('navigator', {
            ...navigator,
            clipboard: browser,
            permissions: { query: vi.fn(async () => ({ state: 'granted' })) },
        });
    });

    afterEach(() => {
        vi.clearAllTimers();
        vi.useRealTimers();
        vi.restoreAllMocks();
        vi.unstubAllGlobals();
    });

    it('reads once at the start, and then once for each change', async () => {
        // oracle: mutant reading in every round, or ignoring the event.
        const { clipboard } = await started();
        await rounds();
        expect(browser.read).toHaveBeenCalledTimes(1);
        expect(sent).toHaveBeenCalledTimes(1);

        browser.copy(1, 2, 4);
        await rounds();
        expect(browser.read).toHaveBeenCalledTimes(2);
        expect(sent).toHaveBeenCalledTimes(2);
        clipboard.dispose();
    });

    it('does not send the same content again', async () => {
        // oracle: mutant sending whatever was read, without comparing it with the last content.
        const { clipboard } = await started();
        await rounds();

        browser.copy(1, 2, 3);
        await rounds();
        expect(browser.read).toHaveBeenCalledTimes(2);
        expect(sent).toHaveBeenCalledTimes(1);
        clipboard.dispose();
    });

    it('reads a change again that comes during a read', async () => {
        // oracle: mutant clearing the change after the read instead of before it.
        const { clipboard } = await started();
        await rounds();

        browser.read.mockImplementationOnce(async () => {
            browser.copy(7);
            return [];
        });
        browser.copy(6);
        await rounds();
        expect(browser.read).toHaveBeenCalledTimes(3);
        expect(sent).toHaveBeenCalledTimes(2);
        clipboard.dispose();
    });

    it('keeps a change until the page has the focus', async () => {
        // oracle: mutant forgetting a change that comes while the page may not read the clipboard.
        const { clipboard } = await started();
        await rounds();

        vi.mocked(document.hasFocus).mockReturnValue(false);
        browser.copy(4);
        await rounds();
        expect(browser.read).toHaveBeenCalledTimes(1);

        vi.mocked(document.hasFocus).mockReturnValue(true);
        await rounds();
        expect(browser.read).toHaveBeenCalledTimes(2);
        expect(sent).toHaveBeenCalledTimes(2);
        clipboard.dispose();
    });

    it('reads once when the focus returns, even without an event', async () => {
        // oracle: reference https://developer.chrome.com/blog/clipboardchange, "The event only fires when the document
        // has focus."
        const { clipboard } = await started();
        await rounds();

        vi.mocked(document.hasFocus).mockReturnValue(false);
        browser.image = new Uint8Array([9]);
        await rounds();
        expect(browser.read).toHaveBeenCalledTimes(1);

        vi.mocked(document.hasFocus).mockReturnValue(true);
        clipboard.flushFocused();
        await rounds();
        expect(browser.read).toHaveBeenCalledTimes(2);
        expect(sent).toHaveBeenCalledTimes(2);
        clipboard.dispose();
    });

    it('tries again after a failed read', async () => {
        // oracle: mutant forgetting a change whose read failed.
        const { clipboard } = await started();
        await rounds();

        browser.read.mockRejectedValueOnce(new Error('busy'));
        browser.copy(5);
        await rounds();
        expect(browser.read).toHaveBeenCalledTimes(3);
        expect(sent).toHaveBeenCalledTimes(2);
        clipboard.dispose();
    });

    it('sends a change after monitoring was suppressed while reading it', async () => {
        // oracle: mutant forgetting a change that was read but not sent.
        const { clipboard } = await started();
        await rounds();

        browser.read.mockImplementationOnce(async () => {
            clipboard.suppressMonitoring();
            return [{ types: ['image/png'], getType: async () => ({ arrayBuffer: async () => browser.image.buffer }) }];
        });
        browser.copy(8);
        await rounds();
        expect(sent).toHaveBeenCalledTimes(1);

        clipboard.resumeMonitoring();
        await rounds();
        expect(sent).toHaveBeenCalledTimes(2);
        clipboard.dispose();
    });

    it('reads again when the next session starts', async () => {
        // oracle: mutant a new session keeping what the last one had read.
        const { service, clipboard } = await started();
        await rounds();

        service.shutdown();
        service.sessionStartedObservable.publish(null);
        await rounds();
        expect(browser.read).toHaveBeenCalledTimes(2);
        clipboard.dispose();
    });

    it('removes its listener when disposed', async () => {
        // oracle: mutant leaving the listener on the clipboard of the page.
        const removed = vi.fn();
        const add = vi.spyOn(browser, 'addEventListener');
        const { clipboard } = await started();
        (add.mock.calls[0][2] as AddEventListenerOptions).signal?.addEventListener('abort', removed);

        clipboard.dispose();
        expect(removed).toHaveBeenCalled();
    });
});
