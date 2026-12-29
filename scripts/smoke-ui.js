/*
 * End-to-end smoke test for the desktop UI (WebView2 + Rust backend).
 *
 * Launches the real app with WebView2 remote debugging, drives the renderer
 * through the Chrome DevTools Protocol, starts a recovery, and waits for the
 * result page. Uses only Node built-ins. Example:
 *
 *   node scripts/smoke-ui.js --path "recovery\Arc_Raiders corrupted.mp4"
 *
 * Set NVIDIA_FIX_EXE to test a specific build (default: target/release).
 */
const { spawn } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");

const APP_DIR = path.resolve(__dirname, "..");
const EXE =
  process.env.NVIDIA_FIX_EXE ||
  path.join(APP_DIR, "target", "release", process.platform === "win32" ? "nvidia-fix-desktop.exe" : "nvidia-fix-desktop");
const PORT = 9333;
// Absolute path: the system directory is fixed and not writable by a standard
// user, unlike whatever PATH happens to point at. SystemRoot is the OS's own
// answer for the Windows drive, with the conventional location as fallback.
const TASKKILL = path.join(process.env.SystemRoot ?? String.raw`C:\Windows`, "System32", "taskkill.exe");

function arg(name, fallback) {
  const index = process.argv.indexOf(`--${name}`);
  return index >= 0 && process.argv[index + 1] ? process.argv[index + 1] : fallback;
}

const videoPath = arg("path", "");
const timeoutMs = Number(arg("timeout", "600000"));
// Optional: --shot <dir> writes home.png and result.png from the real window.
const shotDir = arg("shot", "");
// Optional: --video-only turns the Extra files switch off and expects one file.
const videoOnly = process.argv.includes("--video-only");
const startedAt = Date.now();
if (!videoPath) {
  console.error("Usage: node scripts/smoke-ui.js --path <video> [--timeout ms]");
  process.exit(2);
}
if (!fs.existsSync(EXE)) {
  console.error(`Desktop executable not found: ${EXE}\nBuild it with: cargo build --release`);
  process.exit(2);
}

const child = spawn(EXE, [], {
  cwd: APP_DIR,
  env: {
    ...process.env,
    WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${PORT} --remote-allow-origins=*`,
  },
  stdio: ["ignore", "pipe", "pipe"],
  windowsHide: true,
});

let stderr = "";
child.stderr.on("data", (chunk) => {
  stderr = (stderr + chunk.toString()).slice(-8000);
});
child.stdout.on("data", () => {});
child.on("exit", (code) => {
  if (code && stderr) console.error(stderr);
});

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/**
 * Retries `check` until it returns a truthy value or the deadline passes.
 * `check` may throw to stop early; `detail` renders the last value into the
 * timeout message.
 */
function poll(check, options) {
  const deadline = Date.now() + options.timeoutMs;
  let last = null;
  return new Promise((resolve, reject) => {
    const attempt = () => {
      Promise.resolve()
        .then(check)
        .then((value) => {
          last = value;
          if (value) {
            resolve(value);
            return;
          }
          if (Date.now() >= deadline) {
            const detail = options.detail ? options.detail(last) : "";
            reject(new Error(options.timeoutMessage + detail));
            return;
          }
          setTimeout(attempt, options.intervalMs);
        }, reject);
    };
    attempt();
  });
}

async function findTarget() {
  return poll(
    async () => {
      try {
        const response = await fetch(`http://127.0.0.1:${PORT}/json/list`);
        const targets = await response.json();
        const page = targets.find(
          (target) => target.type === "page" && String(target.url).includes("index.html")
        );
        return page?.webSocketDebuggerUrl ? page : null;
      } catch {
        // WebView2 is still starting.
        return null;
      }
    },
    { timeoutMs: 30000, intervalMs: 400, timeoutMessage: "The desktop window never exposed a debugging target." }
  );
}

function connect(url) {
  return new Promise((resolve, reject) => {
    const socket = new WebSocket(url);
    const pending = new Map();
    const listeners = [];
    let nextId = 1;

    function send(method, params = {}) {
      const id = nextId++;
      socket.send(JSON.stringify({ id, method, params }));
      return new Promise((res, rej) => pending.set(id, { res, rej }));
    }

    socket.addEventListener("open", () => {
      resolve({
        send,
        evaluate(expression) {
          return send("Runtime.evaluate", {
            expression,
            returnByValue: true,
            awaitPromise: true,
          }).then((message) => {
            if (message.exceptionDetails) {
              throw new Error(
                message.exceptionDetails.exception?.description ||
                  message.exceptionDetails.text ||
                  "Renderer exception"
              );
            }
            return message.result?.value;
          });
        },
        onEvent(listener) {
          listeners.push(listener);
        },
        close: () => socket.close(),
      });
    });

    socket.addEventListener("message", (event) => {
      let message;
      try {
        message = JSON.parse(String(event.data));
      } catch {
        return;
      }
      if (!message.id) {
        for (const listener of listeners) listener(message);
        return;
      }
      const waiter = pending.get(message.id);
      if (!waiter) return;
      pending.delete(message.id);
      if (message.error) waiter.rej(new Error(message.error.message));
      else waiter.res(message.result);
    });

    socket.addEventListener("error", () => reject(new Error("CDP socket error")));
  });
}

function killTree() {
  if (process.platform === "win32" && child.pid) {
    spawn(TASKKILL, ["/pid", String(child.pid), "/T", "/F"], {
      stdio: "ignore",
      windowsHide: true,
    });
  } else {
    child.kill("SIGTERM");
  }
}

function reportRendererEvent(message) {
  if (message.method === "Runtime.exceptionThrown") {
    const details = message.params?.exceptionDetails;
    console.error(
      "renderer exception:",
      details?.exception?.description || details?.text || "(unknown)"
    );
  } else if (message.method === "Log.entryAdded") {
    const entry = message.params?.entry;
    if (entry && ["error", "warning"].includes(entry.level)) {
      console.error(`renderer ${entry.level}:`, entry.text);
    }
  }
}

async function openSession() {
  const target = await findTarget();
  const cdp = await connect(target.webSocketDebuggerUrl);
  await cdp.send("Runtime.enable");
  await cdp.send("Log.enable");
  await cdp.send("Page.enable");
  cdp.onEvent(reportRendererEvent);
  return cdp;
}

const HOME_STATE = `({
  ready: document.readyState,
  api: typeof window.nvidiaFix,
  input: Boolean(document.getElementById('video_path')),
  title: document.title,
  href: location.href,
  version: document.getElementById('version')?.textContent,
  body: document.body ? document.body.innerText.slice(0, 400) : '',
  scripts: Array.from(document.scripts).map((s) => s.src)
})`;

async function waitForHome(cdp) {
  let last = null;
  const diagnostics = await poll(
    async () => {
      last = await cdp.evaluate(HOME_STATE);
      return last.ready === "complete" && last.input ? last : null;
    },
    {
      timeoutMs: 15000,
      intervalMs: 300,
      timeoutMessage: "Renderer did not expose the expected UI/API.",
      detail: () => ` last state: ${JSON.stringify(last)}`,
    }
  );
  console.log("renderer diagnostics:", JSON.stringify(diagnostics));
  if (diagnostics.api !== "object") {
    throw new Error("Renderer did not expose the expected UI/API.");
  }
  return diagnostics;
}

async function capture(cdp, name) {
  if (!shotDir) return;
  fs.mkdirSync(shotDir, { recursive: true });
  const shot = await cdp.send("Page.captureScreenshot", { format: "png" });
  const file = path.join(shotDir, name);
  fs.writeFileSync(file, Buffer.from(shot.data, "base64"));
  console.log(`screenshot: ${file}`);
}

const HOME_PREVIEW_STATE = `(() => {
  const wrap = document.getElementById('home-preview');
  const video = document.getElementById('home-video');
  return {
    shown: Boolean(wrap && !wrap.hidden),
    src: video ? video.currentSrc || video.src || '' : '',
    readyState: video ? video.readyState : 0,
    networkState: video ? video.networkState : 0,
    error: video && video.error ? video.error.code + ': ' + video.error.message : '',
    width: video ? video.videoWidth : 0,
    height: video ? video.videoHeight : 0,
    duration: video ? video.duration : 0,
    currentTime: video ? video.currentTime : 0,
    extraLabel: document.getElementById('extras-state')?.textContent || '',
  };
})()`;

async function selectVideo(cdp) {
  await cdp.evaluate(`(() => {
    const input = document.getElementById('video_path');
    input.value = ${JSON.stringify(videoPath)};
    input.dispatchEvent(new Event('input', { bubbles: true }));
    const extras = document.getElementById('include_extras');
    if (extras) {
      extras.checked = ${videoOnly ? "false" : "true"};
      extras.dispatchEvent(new Event('change', { bubbles: true }));
    }
    return true;
  })()`);
  let lastHome = null;
  const state = await poll(
    async () => {
      const current = await cdp.evaluate(HOME_PREVIEW_STATE);
      lastHome = current;
      return current.shown && current.readyState >= 2 && current.width > 0 ? current : null;
    },
    {
      timeoutMs: 30000,
      intervalMs: 300,
      timeoutMessage: "The selected recording never previewed in the home screen.",
      detail: () => ` last state: ${JSON.stringify(lastHome)}`,
    }
  );
  console.log(
    `home preview OK: ${state.width}x${state.height}, source ${state.src.split('/').slice(0, 3).join('/')}/...`
  );
  console.log(`extra files switch: ${videoOnly ? "off" : "on"} - ${state.extraLabel}`);
  return state;
}

async function startRecovery(cdp) {
  return cdp.evaluate(`(() => {
    document.querySelector('input[name=full_decode]').checked = true;
    const go = document.getElementById('go');
    if (go.disabled) throw new Error('Recover button stayed disabled.');
    go.click();
    return true;
  })()`);
}

const RESULT_PREVIEW_STATE = `(() => {
  const wrap = document.getElementById('res-preview-wrap');
  const video = document.getElementById('res-video');
  return {
    shown: Boolean(wrap && !wrap.hidden),
    readyState: video ? video.readyState : 0,
    networkState: video ? video.networkState : 0,
    error: video && video.error ? video.error.code + ': ' + video.error.message : '',
    width: video ? video.videoWidth : 0,
    height: video ? video.videoHeight : 0,
    duration: video ? video.duration : 0,
    currentTime: video ? video.currentTime : 0,
    files: document.querySelectorAll('#res-files .file').length,
    labels: Array.from(document.querySelectorAll('#res-files .file-label')).map((el) => el.textContent),
  };
})()`;

async function waitForResultPreview(cdp) {
  let lastResult = null;
  const state = await poll(
    async () => {
      const current = await cdp.evaluate(RESULT_PREVIEW_STATE);
      lastResult = current;
      return current.shown && current.readyState >= 2 && current.width > 0 ? current : null;
    },
    {
      timeoutMs: 30000,
      intervalMs: 300,
      timeoutMessage: "The recovered video never previewed on the result page.",
      detail: () => ` last state: ${JSON.stringify(lastResult)}`,
    }
  );
  console.log(`result preview OK: ${state.width}x${state.height}, ${state.files} saved file(s): ${state.labels.join(", ")}`);
  return state;
}

const RESULT_STATE = `(() => {
  const result = document.getElementById('result');
  const error = document.getElementById('note');
  const log = document.getElementById('steps');
  return {
    done: Boolean(result && !result.hidden),
    error: Boolean(error && !error.hidden),
    text: error && !error.hidden ? error.textContent : '',
    log: log ? log.innerText : '',
    page: document.body.innerText,
  };
})()`;

async function waitForResult(cdp) {
  let lastLog = "";
  return poll(
    async () => {
      const state = await cdp.evaluate(RESULT_STATE);
      if (state.log && state.log !== lastLog) {
        lastLog = state.log;
        for (const line of state.log.split("\n").slice(-2)) console.log(`  · ${line}`);
      }
      if (state.error) throw new Error(state.text || "The UI reported an error.");
      return state.done ? state : null;
    },
    { timeoutMs, intervalMs: 1000, timeoutMessage: "Timed out waiting for the recovery result." }
  );
}

async function main() {
  const cdp = await openSession();
  await waitForHome(cdp);
  console.log(`launch: home UI ready ${Date.now() - startedAt} ms after process start`);
  await selectVideo(cdp);
  await capture(cdp, "home.png");

  await startRecovery(cdp);
  const state = await waitForResult(cdp);

  const text = state.page || "";
  if (!/Clean video/i.test(text)) {
    throw new Error("The result page did not list the recovered video.");
  }
  const preview = await waitForResultPreview(cdp);
  if (videoOnly) {
    if (preview.files !== 1 || !preview.labels.includes("Clean video")) {
      throw new Error(`Extra files switch was off but the result listed: ${preview.labels.join(", ")}`);
    }
    if (/Early audio|Recovery report/.test(text)) {
      throw new Error("Extra files switch was off but the extra files still appeared.");
    }
  } else if (!preview.labels.includes("Early audio") || !preview.labels.includes("Recovery report")) {
    throw new Error(`Extra files switch was on but files were: ${preview.labels.join(", ")}`);
  }
  console.log("\n--- result page ---");
  console.log(text.replace(/\n{2,}/g, "\n").trim());
  await capture(cdp, "result.png");
  console.log("\nSMOKE TEST PASSED");
  cdp.close();
  killTree();
  process.exit(0);
}

void main().catch((error) => {
  console.error(`SMOKE TEST FAILED: ${error.message}`);
  killTree();
  process.exit(1);
});
