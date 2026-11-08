// theme.js – apply theme, store preference, expose setTheme()
//
// themes.css is the single source of truth. This file does not hold a list of
// theme names: it reads the [data-theme="..."] blocks out of the stylesheet at
// runtime and builds the switcher buttons from them. Adding a theme therefore
// means adding one block to themes.css and nothing else -- the buttons, the
// allowlist and the styles cannot drift apart.
(function() {
  var DEFAULT_THEME = 'green';

  // Filled in by loadThemes() once the stylesheet has been read.
  var themes = [];      // [{ name, label, swatch }]
  var known = [];       // just the names, for validation

  // ---------------------------------------------------------------------
  // Read theme definitions out of themes.css
  // ---------------------------------------------------------------------
  // Walks every stylesheet rule looking for [data-theme="x"] selectors and
  // pulls --theme-label / --theme-swatch out of each. Same-origin sheets can
  // be read via cssRules; a cross-origin sheet throws and is skipped.
  function loadThemes() {
    var found = [];
    var seen = {};

    for (var i = 0; i < document.styleSheets.length; i++) {
      var sheet = document.styleSheets[i];
      var rules;
      try {
        rules = sheet.cssRules;
      } catch (e) {
        continue; // cross-origin, can't inspect
      }
      if (!rules) continue;

      for (var j = 0; j < rules.length; j++) {
        var rule = rules[j];
        if (!rule.selectorText) continue;

        var m = rule.selectorText.match(/^\[data-theme=["']([^"']+)["']\]$/);
        if (!m) continue;

        var name = m[1];
        if (seen[name]) continue;
        seen[name] = true;

        var style = rule.style;
        var label = style.getPropertyValue('--theme-label').trim();
        var swatch = style.getPropertyValue('--theme-swatch').trim();
        var outline = style.getPropertyValue('--theme-swatch-outline').trim();

        // Strip the surrounding quotes CSS requires for string-ish values.
        label = label.replace(/^["']|["']$/g, '');

        found.push({
          name: name,
          label: label || name,
          swatch: swatch || '#888888',
          outline: outline || ''
        });
      }
    }

    return found;
  }

  // ---------------------------------------------------------------------
  // Build the switcher buttons
  // ---------------------------------------------------------------------
  function buildSwitcher() {
    var containers = document.querySelectorAll('.theme-buttons');
    if (!containers.length) return;

    for (var c = 0; c < containers.length; c++) {
      var box = containers[c];
      box.innerHTML = '';

      for (var t = 0; t < themes.length; t++) {
        var theme = themes[t];
        var btn = document.createElement('button');
        btn.className = 'theme-btn';
        btn.setAttribute('data-theme', theme.name);
        btn.setAttribute('title', theme.label);
        btn.style.background = theme.swatch;
        if (theme.outline) {
          // Ring-style swatch (black tile, coloured outline). The colour is
          // applied by the .theme-btn[data-outline] rule in themes.css.
          btn.setAttribute('data-outline', '');
          btn.style.setProperty('--theme-swatch-outline', theme.outline);
        }
        btn.addEventListener('click', makeHandler(theme.name));
        box.appendChild(btn);

        // The original hand-written buttons were separated by newlines in the
        // markup, and those whitespace text nodes are what produced the gaps
        // between them. Built nodes have no such separators, so add one
        // explicitly to keep the same spacing.
        if (t < themes.length - 1) box.appendChild(document.createTextNode(' '));
      }
    }
  }

  // onclick via addEventListener rather than an inline attribute, so a theme
  // name containing a quote can't break out of the markup.
  function makeHandler(name) {
    return function() { window.setTheme(name); };
  }

  // ---------------------------------------------------------------------
  // Apply + persist
  // ---------------------------------------------------------------------
  function applyTheme(name) {
    document.documentElement.setAttribute('data-theme', name);
  }

  function updateSwitcherUI(theme) {
    var select = document.getElementById('themeSelect');
    if (select) select.value = theme;

    var btns = document.querySelectorAll('.theme-btn');
    for (var i = 0; i < btns.length; i++) {
      var active = btns[i].getAttribute('data-theme') === theme;
      btns[i].classList.toggle('active', active);
    }
  }

  // 1. Read stored preference, fall back to the default.
  //    Validation against `known` happens after the stylesheet is read, so
  //    the attribute is set optimistically here and corrected below if the
  //    stored name turns out not to exist.
  var stored = localStorage.getItem('theme') || DEFAULT_THEME;
  applyTheme(stored);

  // 2. Expose the switcher. Safe to call before themes are loaded: it just
  //    validates against whatever is known so far.
  window.setTheme = function(themeName) {
    if (!themeName) return;
    if (known.length && known.indexOf(themeName) === -1) return;
    applyTheme(themeName);
    localStorage.setItem('theme', themeName);
    updateSwitcherUI(themeName);
  };

  // 3. Once the stylesheets and DOM are ready, read the theme list, build the
  //    buttons, and re-validate the stored preference against it.
  //
  //    Timing matters here. themes.css is reached through a chain of @imports
  //    (page -> indexpage.css -> master.css -> themes.css), and a nested
  //    @import is not guaranteed to be parsed into document.styleSheets by the
  //    time DOMContentLoaded fires -- that only waits for the top-level <link>.
  //    Reading too early yields zero themes and therefore zero buttons, so we
  //    wait for window.load (all stylesheets settled) and retry briefly if the
  //    sheet still isn't there.
  function init(attempt) {
    attempt = attempt || 0;
    themes = loadThemes();

    if (!themes.length && attempt < 20) {
      // Stylesheet not parsed yet; try again shortly.
      setTimeout(function() { init(attempt + 1); }, 50);
      return;
    }

    known = themes.map(function(t) { return t.name; });

    // A stored theme that no longer exists would leave the page with no
    // variables applied at all, so fall back to the default.
    if (known.length && known.indexOf(stored) === -1) {
      stored = DEFAULT_THEME;
      applyTheme(stored);
      localStorage.setItem('theme', stored);
    }

    buildSwitcher();
    updateSwitcherUI(stored);
  }

  function start() {
    // window.load fires after every stylesheet (including nested @imports)
    // has finished loading. Fall back to DOMContentLoaded if load already
    // happened, and to a bare call if neither fires.
    if (document.readyState === 'complete') {
      init();
    } else {
      window.addEventListener('load', function() { init(); });
      // Safety net: if load is delayed by something slow, still try once the
      // DOM is ready -- init() retries on its own if the sheet is missing.
      if (document.readyState === 'loading') {
        document.addEventListener('DOMContentLoaded', function() { init(); });
      }
    }
  }

  start();
})();
