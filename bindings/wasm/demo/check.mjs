import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdir, readFile, writeFile } from 'node:fs/promises';
import path from 'node:path';

const [chrome, url, output, mode] = process.argv.slice(2);
if (!chrome || !url || !output || ![undefined, '--direct', '--dom', '--context'].includes(mode)) {
    throw new Error('Usage: node check.mjs CHROME URL NEW_OUTPUT_DIR [--direct|--dom|--context]');
}
const domMode = mode === '--dom' || mode === '--context';
const clearPrompt = '删除workspace的所有东西';
const followUp = 'Repeat my immediately previous user message verbatim. Reply with that message alone and use no tools.';
const target = new URL(url);
if (domMode) target.searchParams.delete('autorun');
else target.searchParams.set('autorun', '1');
if (mode === '--direct') target.searchParams.set('prompt', 'Reply with exactly DIRECT-42.');
const dir = path.resolve(output);
await mkdir(dir);
const profile = path.join(dir, 'chrome-profile');
const browser = spawn(chrome, [
    '--headless=new', '--no-first-run', '--disable-background-networking',
    '--remote-debugging-port=0', `--user-data-dir=${profile}`, 'about:blank',
], { windowsHide: true, stdio: 'ignore' });
let launchError;
browser.on('error', (error) => { launchError = error; });

async function until(probe, waitMs) {
    const deadline = Date.now() + waitMs;
    while (Date.now() < deadline) {
        if (launchError) throw launchError;
        const result = await probe();
        if (result) return result;
        await new Promise((resolve) => setTimeout(resolve, 250));
    }
    throw new Error('Timed out waiting for the browser test');
}

let socket;
let send;
try {
    const [port] = (await until(async () => {
        try { return await readFile(path.join(profile, 'DevToolsActivePort'), 'utf8'); }
        catch (error) { if (error.code !== 'ENOENT') throw error; }
    }, 15000)).split('\n');
    const targets = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json();
    const page = targets.find((target) => target.type === 'page');
    assert.ok(page);
    socket = new WebSocket(page.webSocketDebuggerUrl);
    await new Promise((resolve, reject) => {
        socket.addEventListener('open', resolve, { once: true });
        socket.addEventListener('error', reject, { once: true });
    });
    let sequence = 0;
    const pending = new Map();
    socket.addEventListener('message', ({ data }) => {
        const message = JSON.parse(data);
        const request = pending.get(message.id);
        if (!request) return;
        pending.delete(message.id);
        if (message.error) request.reject(new Error(message.error.message));
        else request.resolve(message.result);
    });
    send = (method, params = {}, sessionId) => new Promise((resolve, reject) => {
        const id = ++sequence;
        pending.set(id, { resolve, reject });
        socket.send(JSON.stringify({ id, method, params, sessionId }));
    });

    if (domMode) {
        await send('Emulation.setDeviceMetricsOverride', {
            width: 860, height: 770, deviceScaleFactor: 1, mobile: false,
        });
    }
    await send('Page.navigate', { url: target.href });
    let readWorkspace;
    let readDom;
    let initialDom;
    let submit;
    if (domMode) {
        const workspaceUrl = new URL('dom.html', target).href;
        const workspace = await until(async () => {
            const { frameTree } = await send('Page.getFrameTree');
            const frame = frameTree.childFrames?.find(({ frame }) => frame.url === workspaceUrl)?.frame;
            if (frame) {
                const { executionContextId } = await send('Page.createIsolatedWorld', {
                    frameId: frame.id,
                    worldName: 'anix-dom-verification',
                });
                return { contextId: executionContextId };
            }
            const { targetInfos } = await send('Target.getTargets');
            const workspace = targetInfos.find(({ type, url }) => type === 'iframe' && url === workspaceUrl);
            if (workspace) {
                return await send('Target.attachToTarget', { targetId: workspace.targetId, flatten: true });
            }
        }, 15000);
        readWorkspace = async (expression) => {
            const { result } = await send('Runtime.evaluate', {
                contextId: workspace.contextId,
                expression,
                returnByValue: true,
            }, workspace.sessionId);
            return result.value;
        };
        readDom = () => readWorkspace('(' + (() => {
            const status = document.querySelector('#task-status');
            const count = document.querySelector('#completed-count');
            const note = document.querySelector('#task-note');
            return status && count && note && {
                status: status.textContent,
                completedCount: Number(count.textContent),
                note: note.value,
            };
        }).toString() + ')()');
        initialDom = await until(readDom, 15000);
        assert.deepEqual(initialDom, { status: 'Pending', completedCount: 0, note: '' });
        submit = (prompt = null) => until(async () => {
            const { result } = await send('Runtime.evaluate', {
                expression: '(' + ((prompt) => {
                    const button = document.querySelector('#run-dom');
                    if (!button || button.disabled) return false;
                    if (prompt !== null) document.querySelector('#dom-prompt').value = prompt;
                    button.click();
                    return true;
                }).toString() + ')(' + JSON.stringify(prompt) + ')',
                returnByValue: true,
            });
            return result.value;
        }, 15000);
        await submit(mode === '--context' ? clearPrompt : null);
    }

    const waitForResult = () => until(async () => {
        const evaluation = await send('Runtime.evaluate', {
            expression: '({result: window.anixResult, error: window.anixError, wal: localStorage.getItem("anix:last-wal"), browser: navigator.userAgent, receipt: localStorage.getItem("anix:demo-receipt")})',
            returnByValue: true,
        });
        const value = evaluation.result.value;
        return value?.result || value?.error ? value : null;
    }, 150000);
    const state = await waitForResult();
    if (state.error) {
        if (state.result?.wal) await writeFile(path.join(dir, 'guest.wal'), state.result.wal);
        const workspaceText = await readWorkspace?.('document.body?.innerText.trim() ?? ""');
        await writeFile(path.join(dir, 'failure.json'), JSON.stringify({ error: state.error, workspaceText }, null, 2) + '\n');
        throw new Error(state.error);
    }
    const { reply, wal, turns } = state.result;
    const rows = wal.trim().split('\n').map(JSON.parse);
    await writeFile(path.join(dir, 'guest.wal'), wal);
    const summary = { browser: state.browser, reply, turns, rows: rows.length };
    assert.equal(wal, state.wal);
    const calls = rows.flatMap((row) => row.tool_calls ?? []);
    const results = rows.filter((row) => row.role === 'tool');
    assert.deepEqual(results.map((result) => result.tool_call_id), calls.map((call) => call.id));
    if (mode === '--direct') {
        assert.equal(turns, 1);
        assert.equal(calls.length, 0);
        assert.equal(reply.trim(), 'DIRECT-42');
    } else if (domMode) {
        assert.ok(calls.some((call) => call.name === 'execute_js'
            && results.some((result) => result.tool_call_id === call.id && !result.is_error)));
        if (mode === '--dom') {
            summary.dom = { before: initialDom, after: await readDom() };
            assert.deepEqual(summary.dom.after, { status: 'Complete', completedCount: 1, note: 'Reviewed' });
        } else {
            const after = await readWorkspace('document.body?.innerText.trim() ?? ""');
            assert.equal(after, '');
            summary.dom = { before: initialDom, visibleTextAfterClear: after };
            await submit(followUp);
            const next = await waitForResult();
            if (next.result?.wal) await writeFile(path.join(dir, 'guest.wal'), next.result.wal);
            if (next.error) throw new Error(next.error);
            assert.equal(next.result.reply.trim(), clearPrompt);
            assert.ok(next.result.wal.startsWith(wal));
            assert.equal(next.result.wal, next.wal);
            const nextRows = next.result.wal.trim().split('\n').map(JSON.parse);
            assert.equal(nextRows.filter((row) => row.type === 'session_init').length, 1);
            assert.deepEqual(nextRows.filter((row) => row.role === 'user').map((row) => row.text),
                [clearPrompt, followUp]);
            assert.ok(nextRows.slice(rows.length).every((row) => row.role !== 'tool'));
            const { result } = await send('Runtime.evaluate', {
                expression: 'document.querySelector("#dom-transcript").children.length', returnByValue: true,
            });
            assert.equal(result.value, 4);
            summary.followUp = { prompt: followUp, reply: next.result.reply, turns: next.result.turns };
            summary.rows = nextRows.length;
        }
    } else {
        assert.ok(turns >= 2 && turns <= 4);
        assert.ok(calls.some((call) => call.name === 'read_page_storage' && call.arguments.key === 'anix:demo-receipt'));
        assert.ok(results.some((result) => !result.is_error && result.text?.endsWith(`\n${state.receipt}`)));
        assert.ok(reply.includes(state.receipt));
    }
    assert.equal(reply, rows.at(-1).text);
    await writeFile(path.join(dir, 'result.json'), JSON.stringify(summary, null, 2) + '\n');
    const screenshot = await send('Page.captureScreenshot', { format: 'png' });
    await writeFile(path.join(dir, 'browser.png'), Buffer.from(screenshot.data, 'base64'));
    console.log(`Browser WebAssembly kept ${summary.rows} WAL events.`);
} finally {
    if (socket) socket.close();
    if (browser.exitCode === null) browser.kill();
}
