import init, {
    BrowserSession,
    LlmStreamDecoder,
    classify_llm_http_error,
    encode_llm_request,
    run_agent,
} from './anix_browser.js';

const button = document.querySelector('#run');
const domButton = document.querySelector('#run-dom');
const domPrompt = document.querySelector('#dom-prompt');
const frame = document.querySelector('#dom-frame');
const status = document.querySelector('#status');
const display = document.querySelector('#reply');
const transcript = document.querySelector('#dom-transcript');
let domSession;
const wasm = init();
const domReady = new Promise((resolve) => {
    frame.addEventListener('load', resolve, { once: true });
    frame.src = './dom.html';
});
domReady.then(() => { domButton.disabled = button.disabled; });

async function executeJs({ code }) {
    await domReady;
    const workspace = frame.contentWindow;
    const id = crypto.randomUUID();
    return new Promise((resolve, reject) => {
        function receive({ source, data }) {
            if (source !== workspace || data?.type !== 'anix:js-result' || data.id !== id) return;
            window.removeEventListener('message', receive);
            clearTimeout(timer);
            if (data.error !== undefined) reject(data.error);
            else resolve(data.text);
        }

        const timer = setTimeout(() => {
            window.removeEventListener('message', receive);
            reject('JavaScript execution did not return a result.');
        }, 10000);
        window.addEventListener('message', receive);
        workspace.postMessage({ type: 'anix:execute-js', id, code }, '*');
    });
}

const parameters = (argument) => ({
    type: 'object',
    properties: { [argument]: { type: 'string' } },
    required: [argument],
    additionalProperties: false,
});
const browserTools = [
    {
        name: 'read_page_storage',
        description: 'Read a value saved in this page’s browser storage by key.',
        parameters: parameters('key'),
        invoke: async ({ key }) => {
            const value = localStorage.getItem(key);
            if (value === null) throw new Error('No value for that key');
            return value;
        },
    },
    {
        name: 'get_browser_language',
        description: 'Read the current browser language.',
        parameters: { type: 'object', properties: {}, additionalProperties: false },
        invoke: () => navigator.language,
    },
];
const domTools = [
    {
        name: 'execute_js',
        description: 'Run JavaScript in the visible DOM workspace. Use document to inspect or edit it, await for async work, and return a value to report what you observed. Return values are JSON-encoded.',
        parameters: parameters('code'),
        invoke: executeJs,
    },
];
const query = new URLSearchParams(location.search);
const defaultPrompt = query.get('prompt') ?? 'Return the exact receipt this page saved under anix:demo-receipt.';
const defaultInstructions = 'Use the available capabilities when you need to observe local data. Reply briefly.';
const domInstructions = 'The workspace is the editable DOM in the iframe. Inspect the relevant state before editing, then read it back in the same tool call when possible. A verified empty workspace satisfies a request to clear it. Use conversation history for follow-ups and give a short final reply once the request is answered.';

async function inferDirect(request, config) {
    const encoded = JSON.parse(encode_llm_request(config.dialect, request, JSON.stringify({
        base_url: config.baseUrl || undefined,
        api_key: config.apiKey || undefined,
        model: config.model,
        browser_direct: true,
    })));
    const headers = Object.fromEntries(encoded.headers);
    const response = await fetch(encoded.url, {
        method: encoded.method,
        headers,
        body: encoded.body,
    });
    if (!response.ok) {
        const errBody = await response.text().catch(() => '');
        return classify_llm_http_error(response.status, errBody, encoded.has_media) + '\n';
    }
    const decoder = new LlmStreamDecoder(config.dialect);
    try {
        const respHeaders = [];
        response.headers.forEach((value, key) => respHeaders.push([key, value]));
        decoder.on_response_headers(JSON.stringify(respHeaders));
        const lines = [];
        const pushEvents = (jsonArr) => {
            for (const ev of JSON.parse(jsonArr)) lines.push(JSON.stringify(ev));
        };
        if (response.body) {
            const reader = response.body.getReader();
            while (true) {
                const { done, value } = await reader.read();
                if (done) break;
                pushEvents(decoder.feed(value));
                if (decoder.is_terminated()) break;
            }
        } else {
            pushEvents(decoder.feed(new Uint8Array(await response.arrayBuffer())));
        }
        pushEvents(decoder.finish());
        return lines.join('\n') + '\n';
    } finally {
        decoder.free();
    }
}

async function infer(request) {
    const directDialect = query.get('dialect');
    const directModel = query.get('model');
    if (directDialect && directModel) {
        return inferDirect(request, {
            dialect: directDialect,
            model: directModel,
            baseUrl: query.get('base_url') ?? '',
            apiKey: query.get('api_key') ?? sessionStorage.getItem('anix:api-key') ?? '',
        });
    }
    const response = await fetch('/provider', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: request,
    });
    if (!response.ok) throw new Error('Provider relay returned HTTP ' + response.status);
    return response.text();
}

function message(speaker, text) {
    const entry = document.createElement('article');
    const label = document.createElement('strong');
    const content = document.createElement('pre');
    label.textContent = speaker;
    content.textContent = text;
    entry.append(label, content);
    transcript.append(entry);
    transcript.scrollTop = transcript.scrollHeight;
}

async function run(prompt, isDom = false) {
    if (button.disabled) return;
    delete window.anixResult;
    delete window.anixError;
    button.disabled = true;
    domButton.disabled = true;
    display.hidden = true;
    if (isDom) message('You', prompt);
    status.textContent = 'Running agent…';
    try {
        await wasm;
        const tools = isDom ? domTools : browserTools;
        const definitions = JSON.stringify(tools.map(({ invoke, ...definition }) => definition));
        const invoke = (name, args) => tools.find((tool) => tool.name === name).invoke(JSON.parse(args));
        let result;
        if (isDom) {
            domSession ??= new BrowserSession(domInstructions, crypto.randomUUID(), infer, definitions, invoke);
            result = JSON.parse(await domSession.send(prompt));
        } else {
            localStorage.setItem('anix:demo-receipt', crypto.randomUUID());
            result = JSON.parse(await run_agent(
                defaultInstructions, prompt, crypto.randomUUID(), infer, definitions, invoke,
            ));
        }
        localStorage.setItem('anix:last-wal', result.wal);
        window.anixResult = result;
        if (result.error) {
            window.anixError = result.error;
            message('Agent stopped', result.error);
            status.textContent = 'History saved. You can send a follow-up.';
            return;
        }
        if (isDom) {
            message('Agent', result.reply);
        } else {
            display.textContent = result.reply;
            display.hidden = false;
        }
        status.textContent = `${result.turns} model turns completed. WAL saved in browser storage.`;
    } catch (error) {
        window.anixError = String(error);
        status.textContent = window.anixError;
    } finally {
        button.disabled = false;
        domButton.disabled = false;
    }
}

function sendDom(prompt) {
    const text = prompt.trim();
    if (!text || domButton.disabled) return;
    domPrompt.value = '';
    run(text, true);
}

button.addEventListener('click', () => run(defaultPrompt));
document.querySelector('#dom-form').addEventListener('submit', (event) => {
    event.preventDefault();
    sendDom(domPrompt.value);
});
if (query.get('autorun') === 'dom') domReady.then(() => sendDom(query.get('prompt') ?? domPrompt.value));
else if (query.has('autorun')) run(defaultPrompt);
