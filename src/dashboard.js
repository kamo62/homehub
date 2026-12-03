"use strict";

const id = (name) => document.getElementById(name);
const channels = [
  ["pv_w", "--sun"], ["load_w", "--load"], ["grid_w", "--grid"], ["battery_w", "--battery"],
];
const buttons = [...document.querySelectorAll("[data-days]")];
const number = new Intl.NumberFormat(undefined, {maximumFractionDigits: 0});
let selectedDays = 0;
let historyRequest = 0;
let plotted = null;

function bounds(days) {
  const current = new Date();
  const end = Math.floor(current.getTime() / 1000) + 1;
  if (days) return [end - days * 86400, end];
  current.setHours(0, 0, 0, 0);
  return [Math.floor(current.getTime() / 1000), end];
}

function query(from, to, bucket) {
  return new URLSearchParams({from, to, bucket}).toString();
}

async function read(path) {
  const response = await fetch(path);
  if (!response.ok) throw new Error(response.status);
  return response.json();
}

async function refreshLive() {
  const status = id("status");
  try {
    const {status: state, sample} = await read("/api/latest");
    status.dataset.state = state;
    if (!sample) {
      status.textContent = "Waiting for telemetry";
      return;
    }
    const when = new Date(sample.timestamp * 1000).toLocaleTimeString();
    const prefix = sample.source === "demo" ? "Simulated data · " : "";
    status.textContent = prefix + (state === "stale" ? "Last reading · " : "Updated · ") + when;
    id("source").textContent = sample.source === "demo" ? "Demo feed" : sample.source;
    const m = sample.metrics;
    for (const [channel] of channels) {
      id(channel).textContent = m[channel] == null ? "—" : number.format(Math.abs(m[channel])) + " W";
    }
    id("pv-detail").textContent = m.pv_w == null ? "Unavailable" : "Generating";
    id("load-detail").textContent = m.load_w == null ? "Unavailable" : "Consumption";
    id("grid-detail").textContent = m.grid_w == null ? "Unavailable" : m.grid_w < 0 ? "Exporting" : m.grid_w > 0 ? "Importing" : "Idle";
    const charge = m.soc_pct == null ? "" : " · " + number.format(m.soc_pct) + "%";
    id("battery-detail").textContent = (m.battery_w == null ? "Power unavailable" : m.battery_w < 0 ? "Charging" : m.battery_w > 0 ? "Discharging" : "Idle") + charge;
  } catch {
    status.dataset.state = "error";
    status.textContent = "Telemetry unavailable";
  }
}

async function refreshEnergy() {
  const [from, to] = bounds(0);
  const label = id("energy-status");
  try {
    const {energy} = await read("/api/energy?" + query(from, to, 60));
    let covered = [];
    for (const [name, estimate] of Object.entries(energy)) {
      id("energy-" + name).textContent = estimate.kwh == null ? "—" : estimate.kwh.toFixed(2) + " kWh";
      if (estimate.kwh != null) covered.push(estimate.covered_seconds);
    }
    label.textContent = covered.length ? "Estimated from sampled power · " +
      Math.min(100, Math.floor(100 * Math.min(...covered) / (to - from))) + "% coverage or more"
      : "Waiting for enough samples to estimate totals";
  } catch {
    label.textContent = "Energy totals unavailable";
  }
}

async function refreshHistory() {
  const request = ++historyRequest;
  const [from, to] = bounds(selectedDays);
  const interval = selectedDays === 30 ? 3600 : selectedDays === 7 ? 600 : 60;
  const range = query(from, to, interval);
  id("export").href = "/api/history.csv?" + range;
  id("chart-status").textContent = "Loading history…";
  try {
    const data = await read("/api/history?" + range);
    if (request !== historyRequest) return;
    plotted = {from, to, ...data};
    draw();
    id("chart-status").textContent = data.points.length ?
      "Power in watts · " + data.bucket_seconds / 60 + "-minute averages" : "No readings in this period";
  } catch {
    if (request !== historyRequest) return;
    plotted = null;
    draw();
    id("chart-status").textContent = "History unavailable";
  }
}

function draw() {
  const canvas = id("chart");
  const width = canvas.clientWidth;
  const height = canvas.clientHeight;
  if (width < 100) return;
  const ratio = window.devicePixelRatio || 1;
  canvas.width = width * ratio;
  canvas.height = height * ratio;
  if (!plotted || !plotted.points.length) return;
  const {points, from, to, bucket_seconds: step} = plotted;
  const ctx = canvas.getContext("2d");
  ctx.scale(ratio, ratio);
  const palette = getComputedStyle(document.documentElement);
  const values = points.flatMap(point => channels.map(([key]) => point[key]).filter(value => value != null));
  const max = Math.max(1, ...values);
  const min = Math.min(0, ...values);
  const left = 57, top = 17, right = width - 12, bottom = height - 27;
  const x = timestamp => left + (right - left) * (timestamp - from) / (to - from);
  const y = value => bottom - (bottom - top) * (value - min) / (max - min);

  ctx.font = "12px system-ui";
  ctx.fillStyle = palette.getPropertyValue("--muted");
  ctx.strokeStyle = palette.getPropertyValue("--line");
  for (const level of [...new Set([min, 0, max])]) {
    ctx.beginPath();
    ctx.moveTo(left, y(level));
    ctx.lineTo(right, y(level));
    ctx.stroke();
    ctx.fillText(number.format(level), 5, y(level) + 4);
  }

  const dateFormat = selectedDays ? {month: "short", day: "numeric"} : {hour: "numeric", minute: "2-digit"};
  const display = time => new Date(time * 1000).toLocaleString(undefined, dateFormat);
  ctx.fillText(display(from), left, height - 8);
  const end = display(to);
  ctx.fillText(end, right - ctx.measureText(end).width, height - 8);

  ctx.save();
  ctx.beginPath();
  ctx.rect(left, top - 3, right - left, bottom - top + 6);
  ctx.clip();
  ctx.lineWidth = 2;
  for (const [key, colour] of channels) {
    ctx.strokeStyle = ctx.fillStyle = palette.getPropertyValue(colour);
    let previous = null;
    for (const point of points) {
      if (point[key] == null) { previous = null; continue; }
      const time = Math.max(from, point.timestamp);
      if (previous && point.timestamp - previous.timestamp <= step) {
        ctx.beginPath();
        ctx.moveTo(x(Math.max(from, previous.timestamp)), y(previous[key]));
        ctx.lineTo(x(time), y(point[key]));
        ctx.stroke();
      } else {
        ctx.fillRect(x(time), y(point[key]), 2, 2);
      }
      previous = point;
    }
  }
  ctx.restore();
}

for (const button of buttons) {
  button.addEventListener("click", () => {
    selectedDays = Number(button.dataset.days);
    buttons.forEach(item => item.setAttribute("aria-pressed", String(item === button)));
    refreshHistory();
  });
}
window.addEventListener("resize", draw);
refreshLive();
refreshEnergy();
refreshHistory();
setInterval(refreshLive, 5000);
setInterval(() => { refreshEnergy(); refreshHistory(); }, 60000);
