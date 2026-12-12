// EvoBuddy workbench bridge. Injected by plugin_web_server; do not edit.
(function () {
  "use strict";
  var bridge = (window.__EVOBUDDY_BRIDGE__ = {});
  var source = null;
  var topicHandlers = {};

  function ensureStream() {
    if (source && source.readyState !== 2 /* CLOSED */) return source;
    source = new EventSource("./events");
    // A fresh stream carries no listeners, so every topic already in use has
    // to be re-attached — otherwise a stream that ended definitively (closed
    // by the page or rejected with a non-2xx status) silently stops
    // delivering to whichever topic was subscribed first.
    for (var topic in topicHandlers) {
      source.addEventListener(topic, dispatch);
    }
    // EventSource reconnects on its own; listeners registered below survive
    // because they live on this object, and the server replays nothing — it
    // simply resumes forwarding plugin frames.
    return source;
  }

  function dispatch(event) {
    var handlers = topicHandlers[event.type];
    if (!handlers) return;
    var data;
    try { data = JSON.parse(event.data); } catch (e) { return; }
    for (var i = 0; i < handlers.length; i++) {
      try { handlers[i](data); } catch (e) { setTimeout(function () { throw e; }); }
    }
  }

  bridge.invoke = function (cmd, args) {
    return fetch("./rpc", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ cmd: cmd, args: args === undefined ? {} : args }),
    })
      .then(function (res) { return res.json(); })
      .then(function (body) {
        if (body && body.error) {
          var err = new Error(body.error.message || "plugin rpc failed");
          err.code = body.error.code;
          throw err;
        }
        return body && body.result !== undefined ? body.result : body;
      });
  };

  bridge.subscribe = function (topic, callback) {
    ensureStream();
    if (!topicHandlers[topic]) {
      topicHandlers[topic] = [];
      source.addEventListener(topic, dispatch);
    }
    topicHandlers[topic].push(callback);
    return function () {
      var list = topicHandlers[topic];
      if (!list) return;
      var index = list.indexOf(callback);
      if (index >= 0) list.splice(index, 1);
    };
  };

  bridge.onContextOpen = function (callback) {
    return bridge.subscribe("host.context_open", callback);
  };

  bridge.draftChatPrompt = function (prompt) {
    return fetch("./action", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ type: "draft_chat_prompt", prompt: prompt }),
    }).then(function (res) { return res.ok; });
  };

  // `eb-action://workbench/<id>?...` links (§3.4): a click inside any plugin
  // page is intercepted here and handed to the host, which validates the id
  // and routes. The page never navigates to the foreign scheme itself.
  bridge.openWorkbench = function (id, params) {
    var query = "";
    if (params) {
      var parts = [];
      for (var key in params) {
        if (Object.prototype.hasOwnProperty.call(params, key)) {
          parts.push(encodeURIComponent(key) + "=" + encodeURIComponent(String(params[key])));
        }
      }
      query = parts.length ? "?" + parts.join("&") : "";
    }
    return postAction({ type: "open_eb_action", uri: "eb-action://workbench/" + id + query });
  };

  function postAction(body) {
    return fetch("./action", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    }).then(function (res) { return res.ok; });
  }

  document.addEventListener("click", function (event) {
    var target = event.target;
    while (target && target !== document && !(target.tagName === "A" && target.href)) {
      target = target.parentNode;
    }
    if (!target || target === document) return;
    var href = target.getAttribute("href") || "";
    if (href.indexOf("eb-action:") !== 0) return;
    event.preventDefault();
    postAction({ type: "open_eb_action", uri: href });
  }, true);
})();
