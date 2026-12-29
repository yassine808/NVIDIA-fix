// WebView2 bridge: exposes the same window.nvidiaFix surface the renderer used
// when it ran inside Electron. Requests go to the Rust desktop process through
// the WebView2 message channel; responses and progress come back through
// window.__nvidiaFixReceive.
(function () {
  var pending = new Map();
  var nextId = 1;
  var progressListeners = [];

  function send(payload) {
    var text = JSON.stringify(payload);
    if (window.chrome && window.chrome.webview && window.chrome.webview.postMessage) {
      window.chrome.webview.postMessage(text);
      return;
    }
    if (window.ipc && window.ipc.postMessage) {
      window.ipc.postMessage(text);
      return;
    }
    throw new Error('The desktop bridge is not available.');
  }

  function invoke(method, params) {
    return new Promise(function (resolve, reject) {
      var id = nextId++;
      pending.set(id, { resolve: resolve, reject: reject });
      try {
        send({ id: id, method: method, params: params === undefined ? null : params });
      } catch (err) {
        pending.delete(id);
        reject(err);
      }
    });
  }

  window.__nvidiaFixReceive = function (text) {
    var message;
    try {
      message = typeof text === 'string' ? JSON.parse(text) : text;
    } catch (err) {
      return;
    }
    if (!message || typeof message !== 'object') return;

    if (message.type === 'progress') {
      progressListeners.slice().forEach(function (listener) {
        try { listener(message.message); } catch (err) { /* a UI callback must not break the run */ }
      });
      return;
    }
    if (message.type !== 'response') return;
    var waiter = pending.get(message.id);
    if (!waiter) return;
    pending.delete(message.id);
    if (message.ok) {
      waiter.resolve(message.result === undefined ? null : message.result);
    } else {
      waiter.reject(new Error(message.error || 'Desktop request failed.'));
    }
  };

  window.nvidiaFix = {
    info: function () { return invoke('info'); },
    preview: function (target) { return invoke('preview', target); },
    previewStart: function (target) { return invoke('previewStart', target); },
    pickVideo: function () { return invoke('pickVideo'); },
    pathForFile: function () { return ''; },
    recover: function (request) { return invoke('recover', request || {}); },
    cancel: function () { return invoke('cancel'); },
    openPath: function (target) { return invoke('openPath', target); },
    showInFolder: function (target) { return invoke('showInFolder', target); },
    copyText: function (text) { return invoke('copyText', text); },
    onProgress: function (listener) {
      progressListeners.push(listener);
      return function () {
        var index = progressListeners.indexOf(listener);
        if (index >= 0) progressListeners.splice(index, 1);
      };
    },
  };
})();
