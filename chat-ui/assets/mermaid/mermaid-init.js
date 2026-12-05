/*
 * Thin shim around the vendored mermaid 11.17.2 bundle (MIT, see LICENSE).
 *
 * Loaded eagerly (tiny); the ~3.5 MB `mermaid.min.js` is only injected the
 * first time a diagram is rendered. Exposes:
 *   window.__mermaidAvailable() -> true once this shim is present
 *   window.__mermaidRender(source) -> Promise<string> (SVG markup)
 * The diagram source is only ever passed as text; Mermaid runs with
 * securityLevel "strict" so labels are encoded and click handlers disabled.
 */
(function () {
  var scriptUrl = new URL("mermaid.min.js", document.currentScript.src).href;
  var loading = null;
  var counter = 0;

  function loadMermaid() {
    if (window.mermaid) return Promise.resolve(window.mermaid);
    if (!loading) {
      loading = new Promise(function (resolve, reject) {
        var script = document.createElement("script");
        script.src = scriptUrl;
        script.onload = function () {
          window.mermaid.initialize({
            startOnLoad: false,
            securityLevel: "strict",
            theme: "dark",
          });
          resolve(window.mermaid);
        };
        script.onerror = function () {
          loading = null;
          reject(new Error("Failed to load " + scriptUrl));
        };
        document.head.appendChild(script);
      });
    }
    return loading;
  }

  window.__mermaidAvailable = function () {
    return true;
  };

  window.__mermaidRender = function (source) {
    return loadMermaid().then(function (mermaid) {
      counter += 1;
      return mermaid.render("mermaid-diagram-" + counter, source).then(function (result) {
        return result.svg;
      });
    });
  };
})();
