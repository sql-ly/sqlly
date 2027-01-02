(function () {
  "use strict";
  var data = JSON.parse(document.getElementById("report-data").textContent);
  var words = data.words;
  var SVG = "http://www.w3.org/2000/svg";

  function fill(template, values) {
    return template.replace(/\{([a-z]+)\}/g, function (hole, name) {
      return Object.prototype.hasOwnProperty.call(values, name) ? values[name] : hole;
    });
  }
  function element(name, text) {
    var made = document.createElement(name);
    if (text !== undefined) made.textContent = text;
    return made;
  }
  function all(selector) {
    return Array.prototype.slice.call(document.querySelectorAll(selector));
  }

  function age() {
    var place = document.getElementById("age");
    if (!place || data.asOf === null) return;
    var minutes = Math.max(0, Math.floor((Date.now() - data.asOf) / 60000));
    var text = minutes < 120
      ? fill(words.minutes, { count: minutes })
      : minutes < 2880
        ? fill(words.hours, { count: Math.floor(minutes / 60) })
        : fill(words.days, { count: Math.floor(minutes / 1440) });
    place.textContent = "(" + text + ")";
  }
  age();
  setInterval(age, 60000);

  var form = document.getElementById("filters");
  if (!form || !data.filters.length) return;

  function number(value, format) {
    if (!format) return String(Number(value.toPrecision(12)));
    var scaled = value * format.m;
    var text = format.d === null
      ? String(Number(Math.abs(scaled).toPrecision(15)))
      : Math.abs(scaled).toFixed(format.d);
    if (format.g && text.indexOf("e") < 0) {
      var parts = text.split(".");
      parts[0] = parts[0].replace(/\B(?=(\d{3})+$)/g, ",");
      text = parts.join(".");
    }
    var sign = scaled < 0 && /[1-9]/.test(text) ? "-" : "";
    return sign + format.a + text + format.z;
  }

  function aggregate(kind, column, rows) {
    if (kind === "count") return rows.length;
    if (kind === "count_non_null") {
      return rows.filter(function (r) { return column.v ? column.v[r] !== null : column.s[r] !== ""; }).length;
    }
    var values = column.v
      ? rows.map(function (r) { return column.v[r]; }).filter(function (v) { return v !== null; })
      : [];
    if (!values.length) return kind === "sum" ? 0 : null;
    if (kind === "min") return values.reduce(function (a, b) { return Math.min(a, b); });
    if (kind === "max") return values.reduce(function (a, b) { return Math.max(a, b); });
    var sum = values.reduce(function (a, b) { return a + b; }, 0);
    return kind === "avg" ? sum / values.length : sum;
  }

  var pickers = data.filters.map(function (filter, n) {
    var picker = { read: null, clear: null };
    function input(type, label) {
      var box = element("label", label);
      var field = element("input");
      field.type = type;
      field.id = "filter-" + n + "-" + type + (label === words.to ? "-to" : "");
      box.appendChild(field);
      field.addEventListener("input", apply);
      return { box: box, field: field };
    }
    if (filter.k === "date") {
      var group = element("fieldset");
      group.appendChild(element("legend", filter.n));
      var from = input("date", words.from);
      var to = input("date", words.to);
      group.appendChild(from.box);
      group.appendChild(to.box);
      form.appendChild(group);
      picker.read = function () {
        var low = from.field.value, high = to.field.value;
        if (!low && !high) return null;
        return function (text) {
          var day = text.slice(0, 10);
          return day !== "" && (!low || day >= low) && (!high || day <= high);
        };
      };
      picker.clear = function () { from.field.value = ""; to.field.value = ""; };
    } else if (filter.k === "text") {
      var search = input("search", filter.n);
      search.field.placeholder = words.contains;
      form.appendChild(search.box);
      picker.read = function () {
        var part = search.field.value.trim().toLowerCase();
        return part ? function (text) { return text.toLowerCase().indexOf(part) >= 0; } : null;
      };
      picker.clear = function () { search.field.value = ""; };
    } else {
      var label = element("label", filter.n);
      var select = element("select");
      select.appendChild(element("option", words.all));
      filter.o.forEach(function (value) {
        select.appendChild(element("option", value === "" ? "–" : value));
      });
      label.appendChild(select);
      form.appendChild(label);
      select.addEventListener("change", apply);
      picker.read = function () {
        if (select.selectedIndex === 0) return null;
        var value = filter.o[select.selectedIndex - 1];
        return function (text) { return text === value; };
      };
      picker.clear = function () { select.selectedIndex = 0; };
    }
    return picker;
  });
  var clear = element("button", words.clear);
  clear.type = "button";
  clear.addEventListener("click", function () {
    pickers.forEach(function (p) { p.clear(); });
    apply();
  });
  form.appendChild(clear);
  form.addEventListener("submit", function (event) { event.preventDefault(); });
  form.hidden = false;

  var tableBoxes = all("[data-table]");
  var kpiBoxes = all("[data-kpi]");
  var chartBoxes = all("[data-chart]");
  kpiBoxes.forEach(function (box) {
    box.original = box.querySelector(".kpi-value").textContent;
  });

  function draw(box, chart, rows) {
    var old = box.querySelector(".redrawn");
    if (old) old.remove();
    var figure = box.querySelector("figure");
    figure.hidden = rows !== null;
    if (rows === null) return;
    var table = data.tables[chart.t];
    var label = table.c[chart.x];
    var order = [], groups = Object.create(null);
    rows.forEach(function (r) {
      var key = label.s[r];
      if (!(key in groups)) { groups[key] = []; order.push(key); }
      groups[key].push(r);
    });
    if (label.v) {
      order.sort(function (a, b) { return label.v[groups[a][0]] - label.v[groups[b][0]]; });
    } else if (order.every(function (k) { return /^\d{4}-\d{2}-\d{2}/.test(k); })) {
      order.sort();
    }
    var series = chart.y.map(function (y) {
      return order.map(function (k) { return aggregate(chart.a, table.c[y], groups[k]); });
    });
    var flat = [].concat.apply([], series).filter(function (v) { return v !== null; });
    var made = element("figure");
    made.className = "redrawn";
    if (!flat.length) {
      made.appendChild(element("p", words.none));
      box.insertBefore(made, box.firstChild);
      return;
    }
    var width = 640, height = 320, left = 80, right = 12, top = 24, bottom = 40;
    var low = Math.min.apply(null, flat.concat(0)), high = Math.max.apply(null, flat.concat(0));
    if (low === high) high = low + 1;
    var step = (width - left - right) / order.length;
    function x(i) { return left + step * (i + 0.5); }
    function y(v) { return top + (height - top - bottom) * (1 - (v - low) / (high - low)); }
    var svg = document.createElementNS(SVG, "svg");
    svg.setAttribute("viewBox", "0 0 " + width + " " + height);
    svg.setAttribute("role", "img");
    svg.setAttribute("aria-label", chart.n.join(", "));
    function add(name, attributes, text) {
      var node = document.createElementNS(SVG, name);
      Object.keys(attributes).forEach(function (k) { node.setAttribute(k, attributes[k]); });
      if (text !== undefined) node.textContent = text;
      svg.appendChild(node);
      return node;
    }
    for (var t = 0; t <= 4; t++) {
      var at = low + ((high - low) * t) / 4;
      add("line", { x1: left, x2: width - right, y1: y(at), y2: y(at), "class": "grid" });
      add("text", { x: left - 6, y: y(at) + 4, "text-anchor": "end" }, number(at, chart.f));
    }
    var every = Math.ceil(order.length / 8);
    order.forEach(function (key, i) {
      if (i % every) return;
      add("text", { x: x(i), y: height - bottom + 18, "text-anchor": "middle" },
        key.length > 12 ? key.slice(0, 11) + "…" : key);
    });
    series.forEach(function (values, s) {
      var colour = "s" + (s % 6);
      if (chart.k === "bar") {
        var wide = (step * 0.8) / series.length;
        values.forEach(function (v, i) {
          if (v === null) return;
          var bar = add("rect", {
            x: x(i) - step * 0.4 + wide * s, width: Math.max(wide - 1, 0.5),
            y: Math.min(y(v), y(0)), height: Math.abs(y(v) - y(0)), "class": "fill " + colour
          });
          var hint = document.createElementNS(SVG, "title");
          hint.textContent = order[i] + ": " + number(v, chart.f);
          bar.appendChild(hint);
        });
      } else {
        var path = "", pen = false;
        values.forEach(function (v, i) {
          if (v === null) { pen = false; return; }
          path += (pen ? "L" : "M") + x(i) + " " + y(v);
          pen = true;
          add("circle", { cx: x(i), cy: y(v), r: 2.5, "class": "fill " + colour });
        });
        add("path", { d: path, "class": "stroke " + colour });
      }
      if (series.length > 1) {
        add("rect", { x: left + s * 130, y: 4, width: 10, height: 10, "class": "fill " + colour });
        add("text", { x: left + s * 130 + 14, y: 13 }, chart.n[s].slice(0, 18));
      }
    });
    made.appendChild(svg);
    box.insertBefore(made, box.firstChild);
  }

  function apply() {
    var tests = pickers.map(function (p) { return p.read(); });
    var active = tests.some(Boolean);
    // Per table: the rows left, or null when a filter in use has no column in
    // it, since its rows would then not be the filtered ones.
    var left = data.tables.map(function (table) {
      var missing = tests.some(function (test, n) { return test && table.f[n] === null; });
      if (missing) return null;
      var rows = [];
      for (var r = 0; r < table.rows; r++) {
        var keep = tests.every(function (test, n) {
          return !test || test(table.c[table.f[n]].s[r]);
        });
        if (keep) rows.push(r);
      }
      return rows;
    });
    function still(box, on) {
      var line = box.querySelector(".still");
      if (line) line.hidden = !on;
    }
    tableBoxes.forEach(function (box, n) {
      var rows = left[n];
      var shown = new Set(rows || []);
      Array.prototype.forEach.call(box.querySelectorAll("tbody tr"), function (tr, r) {
        tr.hidden = rows !== null && !shown.has(r);
      });
      var status = box.querySelector(".status");
      if (!active) status.textContent = "";
      else if (rows === null) status.textContent = "";
      else status.textContent = rows.length
        ? fill(words.match, { shown: rows.length, total: data.tables[n].rows })
        : words.none;
      still(box, active && rows === null);
    });
    kpiBoxes.forEach(function (box, n) {
      var kpi = data.kpis[n];
      var rows = active && kpi ? left[kpi.t] : null;
      var place = box.querySelector(".kpi-value");
      var follows = active && rows !== null;
      if (follows) {
        var column = kpi.c === null || kpi.c === undefined ? null : data.tables[kpi.t].c[kpi.c];
        var value = aggregate(kpi.a, column, rows);
        place.textContent = value === null ? "–" : number(value, kpi.f);
      } else {
        place.textContent = box.original;
      }
      // The comparison, status and trend are about all of the data.
      Array.prototype.forEach.call(
        box.querySelectorAll(".kpi-delta,.kpi-status,.chart-light,.chart-dark"),
        function (part) { part.hidden = follows; });
      still(box, active && !follows);
    });
    chartBoxes.forEach(function (box, n) {
      var chart = data.charts[n];
      var rows = active && chart ? left[chart.t] : null;
      draw(box, chart, rows);
      still(box, active && rows === null);
    });
    all(".takeaway").forEach(function (box) { still(box, active); });
  }
})();
