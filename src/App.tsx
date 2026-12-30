import { useState, useEffect, useCallback, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import DeviceCard, { Device } from "./components/DeviceCard";
import CreateWizard from "./components/CreateWizard";
import QuickActions from "./components/QuickActions";
import ProxyCard from "./components/ProxyCard";
import FileExplorer from "./components/FileExplorer";
import SettingsPanel from "./components/SettingsPanel";
import DeviceIdentityPanel from "./components/DeviceIdentityPanel";
import {
  Gallery,
  Library,
  Manage,
  Tools,
  Screen,
  Metrics,
} from "./components/Studio";
import { studio, task, Preferences, unique, ToastKind, OperationProgress, androidVersion, parseNumericIni } from "./workspace";
import {
  Settings,
  LayoutGrid,
  List,
  Smartphone,
  SunMoon,
  Plus,
  Search,
  Box,
  Layers,
  Terminal,
  Monitor,
  SlidersHorizontal,
  Images,
  Play,
  Square,
  RotateCcw,
  OctagonX,
  Copy,
  Trash2,
  CheckCircle2,
  AlertCircle,
  Info,
  AlertTriangle,
  Zap,
  ChevronDown,
  Check,
  FolderInput,
  Cpu,
  ShieldCheck,
  ExternalLink,
} from "lucide-react";
import { confirm, open } from "@tauri-apps/plugin-dialog";

type ToastItem = { text: string; kind: ToastKind };

type ExternalAvd = {
  name: string;
  avd_name: string;
  path: string | null;
  api_level: number;
  port: number;
  status: string;
};

function statusBadgeKind(status: string): string {
  if (status === "running") return "running";
  if (["starting", "booting", "stopping"].includes(status)) return "busy";
  if (["failed", "unresponsive", "offline"].includes(status)) return "error";
  return "stopped";
}

function StatusFilter({
  value,
  devices,
  onChange,
}: {
  value: string;
  devices: Device[];
  onChange: (next: string) => void;
}) {
  const [openMenu, setOpenMenu] = useState(false);
  const rootRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!openMenu) return;
    const onPointerDown = (e: MouseEvent) => {
      if (rootRef.current && !rootRef.current.contains(e.target as Node)) {
        setOpenMenu(false);
      }
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") setOpenMenu(false);
    };
    document.addEventListener("mousedown", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("mousedown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
    };
  }, [openMenu]);

  const counts = devices.reduce<Record<string, number>>((acc, d) => {
    acc[d.status] = (acc[d.status] || 0) + 1;
    return acc;
  }, {});

  const extraStatuses = Array.from(new Set(devices.map((d) => d.status))).filter(
    (s) => s !== "running" && s !== "stopped",
  );
  const options = [
    { key: "", label: "All", count: devices.length },
    { key: "running", label: "Running", count: counts.running || 0 },
    { key: "stopped", label: "Stopped", count: counts.stopped || 0 },
    ...extraStatuses.map((s) => ({
      key: s,
      label: s.charAt(0).toUpperCase() + s.slice(1),
      count: counts[s] || 0,
    })),
  ];

  const currentLabel =
    options.find((o) => o.key === value)?.label ||
    (value ? value.charAt(0).toUpperCase() + value.slice(1) : "All");

  return (
    <div className="filter-menu" ref={rootRef}>
      <button
        type="button"
        className={`filter-trigger ${openMenu ? "open" : ""} ${value ? "active" : ""}`}
        aria-label="Status"
        aria-haspopup="listbox"
        aria-expanded={openMenu}
        onClick={() => setOpenMenu((v) => !v)}
      >
        {value && <span className={`status-dot ${statusBadgeKind(value)}`} />}
        <span className="filter-trigger-label">{currentLabel}</span>
        <ChevronDown className="filter-chevron" />
      </button>
      {openMenu && (
        <div className="filter-popover" role="listbox" aria-label="Filter by status">
          {options.map((opt) => {
            const active = value === opt.key;
            return (
              <button
                key={opt.key || "__all"}
                type="button"
                role="option"
                aria-selected={active}
                className={`filter-option ${active ? "selected" : ""}`}
                onClick={() => {
                  onChange(opt.key);
                  setOpenMenu(false);
                }}
              >
                <span className="filter-option-main">
                  {opt.key ? (
                    <span className={`status-dot ${statusBadgeKind(opt.key)}`} />
                  ) : (
                    <span className="filter-dot-all" />
                  )}
                  <span>{opt.label}</span>
                </span>
                <span className="filter-option-right">
                  <span className="filter-count">{opt.count}</span>
                  {active && <Check className="filter-check" />}
                </span>
              </button>
            );
          })}
        </div>
      )}
    </div>
  );
}

export default function App() {
  const [devices, setDevices] = useState<Device[]>([]);
  const [selectedDeviceId, setSelectedDeviceId] = useState<string | null>(null);
  const [wizardOpen, setWizardOpen] = useState(false);
  const [fileExplorerDeviceId, setFileExplorerDeviceId] = useState<
    string | null
  >(null);
  const [selectMode, setSelectMode] = useState(false);
  const [selectedIds, setSelectedIds] = useState<Set<string>>(new Set());
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [toast, setToast] = useState<ToastItem | null>(null);

  const [pref, prefs] = useState<Record<string, Preferences>>({});
  const [externalAvds, setExternalAvds] = useState<ExternalAvd[]>([]);
  const [extBusy, setExtBusy] = useState<string | null>(null);
  const [sdkRevision, refreshSdk] = useState(0);
  const [page, go] = useState("devices");
  const [tab, view] = useState(0);
  const [query, filter] = useState("");
  const [status, only] = useState("");
  const [theme, paint] = useState(localStorage.theme || "dark");

  useEffect(() => {
    document.documentElement.dataset.theme = theme;
    document.documentElement.style.colorScheme = theme === "light" ? "light" : "dark";
  }, [theme]);

  // Per-device non-blocking busy & progress tracking
  const [busyMap, setBusyMap] = useState<Record<string, string>>({});
  const [progressMap, setProgressMap] = useState<
    Record<string, OperationProgress>
  >({});
  const [bootSince, setBootSince] = useState<Record<string, number>>({});
  const [nowSec, setNowSec] = useState(() => Math.floor(Date.now() / 1000));

  // Batch queue state (only for multi-device batch operations)
  const [batchJob, setBatchJob] = useState<{
    op: string;
    done: number;
    total: number;
    current: string;
  } | null>(null);
  const cancelBatch = useRef(false);
  const toastTimer = useRef(0);

  // Selected device config health check (detects 1536M RAM / GPU disabled on legacy AVDs)
  const [selectedIni, setSelectedIni] = useState<Record<string, string> | null>(
    null,
  );
  const [selectedEmuError, setSelectedEmuError] = useState<string | null>(null);

  const showToast = useCallback((text: string, kind: ToastKind = "info") => {
    setToast({ text, kind });
    clearTimeout(toastTimer.current);
    toastTimer.current = window.setTimeout(
      () => setToast(null),
      kind === "error" ? 9000 : 4500,
    );
  }, []);

  const loadInFlightRef = useRef(false);
  const lastDevicesJsonRef = useRef("");
  const lastPrefJsonRef = useRef("");
  const lastExtJsonRef = useRef("");
  const lastExtScanAtRef = useRef(0);

  const loadDevices = useCallback(
    async (opts?: { includeExternal?: boolean }) => {
      if (loadInFlightRef.current) return;
      loadInFlightRef.current = true;
      try {
        const list = await invoke<Device[]>("list_devices");
        const listJson = JSON.stringify(list);
        if (listJson !== lastDevicesJsonRef.current) {
          lastDevicesJsonRef.current = listJson;
          setDevices(list);
        }
        setBootSince((prev) => {
          let changed = false;
          const next = { ...prev };
          const now = Math.floor(Date.now() / 1000);
          for (const d of list) {
            if (["starting", "booting", "stopping"].includes(d.status)) {
              if (!next[d.id]) {
                next[d.id] = now;
                changed = true;
              }
            } else if (d.id in next) {
              delete next[d.id];
              changed = true;
            }
          }
          return changed ? next : prev;
        });

        const nowMs = Date.now();
        const shouldScanExternal =
          opts?.includeExternal === true ||
          lastExtScanAtRef.current === 0 ||
          nowMs - lastExtScanAtRef.current >= 15000;
        if (shouldScanExternal) {
          lastExtScanAtRef.current = nowMs;
        }

        const [p, ext] = await Promise.all([
          studio("preferences").catch(() => null),
          shouldScanExternal
            ? studio<ExternalAvd[]>("external_emulators").catch(() => null)
            : Promise.resolve(null),
        ]);
        if (p) {
          const pJson = JSON.stringify(p);
          if (pJson !== lastPrefJsonRef.current) {
            lastPrefJsonRef.current = pJson;
            prefs(p);
          }
        }
        if (Array.isArray(ext)) {
          const extJson = JSON.stringify(ext);
          if (extJson !== lastExtJsonRef.current) {
            lastExtJsonRef.current = extJson;
            setExternalAvds(ext);
          }
        }
      } catch (e) {
        showToast(String(e), "error");
      } finally {
        loadInFlightRef.current = false;
      }
    },
    [showToast],
  );

  const handleStopExternal = useCallback(
    async (ext: ExternalAvd) => {
      if (!ext.port || extBusy) return;
      setExtBusy(ext.avd_name);
      try {
        await studio("stop_external", "", { port: ext.port });
        showToast(`Stopped external emulator ${ext.name}`, "success");
        setTimeout(() => loadDevices({ includeExternal: true }), 800);
      } catch (e) {
        showToast(String(e), "error");
      } finally {
        setExtBusy(null);
      }
    },
    [extBusy, loadDevices, showToast],
  );

  const handleImportExternal = useCallback(
    async (ext: ExternalAvd) => {
      if (!ext.path || extBusy) return;
      setExtBusy(ext.avd_name);
      try {
        if (ext.port > 0) {
          await studio("stop_external", "", { port: ext.port });
          await new Promise((r) => setTimeout(r, 1500));
        }
        const imported = await task<Device>("import", "", {
          path: ext.path,
          name: ext.name,
        });
        showToast(`Imported "${ext.name}" into Soalth`, "success");
        await loadDevices({ includeExternal: true });
        if (imported?.id) setSelectedDeviceId(imported.id);
      } catch (e) {
        showToast(String(e), "error");
      } finally {
        setExtBusy(null);
      }
    },
    [extBusy, loadDevices, showToast],
  );

  // Tick 1s timer only while at least one device is starting/booting/stopping
  useEffect(() => {
    if (Object.keys(bootSince).length === 0) return;
    const tmr = setInterval(
      () => setNowSec(Math.floor(Date.now() / 1000)),
      1000,
    );
    return () => clearInterval(tmr);
  }, [bootSince]);

  useEffect(() => {
    loadDevices({ includeExternal: true });
    studio("info")
      .then((i) => {
        if (!i.sdk || !i.adb || !i.emulator) go("workspace");
        if (
          i.signed &&
          Date.now() - Number(localStorage.lastUpdate || 0) > 86400000
        ) {
          localStorage.lastUpdate = Date.now();
          invoke<string>("upgrade", { install: false })
            .then(async (v) => {
              if (
                v &&
                (await confirm(
                  "Install update " + v,
                ))
              )
                await invoke("upgrade", { install: true });
            })
            .catch(() => {});
        }
      })
      .catch(() => {});

    const interval = setInterval(() => {
      if (!document.hidden) loadDevices();
    }, 5000);
    const onVisChange = () => {
      if (!document.hidden) loadDevices();
    };
    document.addEventListener("visibilitychange", onVisChange);
    const unlisteners: UnlistenFn[] = [];
    let closed = false;

    const hasTauriEvents =
      "__TAURI_INTERNALS__" in window &&
      "transformCallback" in (window as any).__TAURI_INTERNALS__;

    if (hasTauriEvents) {
      listen<OperationProgress>("operation-progress", (ev) => {
        if (closed) return;
        const p = ev.payload;
        if (!p.id) return;
        setProgressMap((prev) => {
          const next = { ...prev };
          if (p.percent === 100) delete next[p.id];
          else next[p.id] = p;
          return next;
        });
      })
        .then((fn) => (closed ? fn() : unlisteners.push(fn)))
        .catch(() => {});

      listen("devices-changed", () => {
        if (!closed) loadDevices();
      })
        .then((fn) => (closed ? fn() : unlisteners.push(fn)))
        .catch(() => {});

      import("@tauri-apps/api/webview")
        .then(({ getCurrentWebview }) =>
          getCurrentWebview().onDragDropEvent((e) => {
            if (e.payload.type !== "drop") return;
            const point = e.payload.position;
            const card = document
              .elementFromPoint(
                point.x / devicePixelRatio,
                point.y / devicePixelRatio,
              )
              ?.closest<HTMLElement>("[data-device]");
            const id = card?.dataset.device,
              apk = e.payload.paths.find((p) =>
                p.toLowerCase().endsWith(".apk"),
              );
            if (id && apk) handleDropApk(id, apk);
          }),
        )
        .then((fn) => (closed ? fn() : unlisteners.push(fn)))
        .catch(() => {});
    }

    const feedback = (e: Event) => {
      const detail = (e as CustomEvent).detail;
      if (detail && typeof detail === "object" && "text" in detail) {
        showToast(detail.text, detail.kind || "info");
      } else {
        showToast(String(detail), "info");
      }
    };

    const shortcuts = (e: KeyboardEvent) => {
      if (e.ctrlKey || e.metaKey) {
        if (e.key === "n") {
          e.preventDefault();
          setWizardOpen(true);
        }
        if (e.key === ",") {
          e.preventDefault();
          setSettingsOpen(true);
        }
        if (e.key === "f") {
          e.preventDefault();
          document.querySelector<HTMLInputElement>("#search")?.focus();
        }
      }
    };

    window.addEventListener("feedback", feedback);
    window.addEventListener("keydown", shortcuts);
    return () => {
      closed = true;
      unlisteners.forEach((fn) => fn());
      clearInterval(interval);
      document.removeEventListener("visibilitychange", onVisChange);
      window.removeEventListener("feedback", feedback);
      window.removeEventListener("keydown", shortcuts);
    };
  }, [loadDevices, showToast]);

  const visible = devices
    .filter(
      (d) =>
        (!status || d.status === status) &&
        [
          d.display_name,
          d.fingerprint_profile,
          pref[d.id]?.group,
          pref[d.id]?.tags,
        ]
          .join(" ")
          .toLowerCase()
          .includes(query.toLowerCase()),
    )
    .sort(
      (a, b) =>
        Number(!!pref[b.id]?.favorite) - Number(!!pref[a.id]?.favorite) ||
        Number(!!b.port) - Number(!!a.port) ||
        a.display_name.localeCompare(b.display_name),
    );

  useEffect(() => {
    if (devices.length === 0) {
      setSelectedDeviceId(null);
      return;
    }
    if (!devices.find((d) => d.id === selectedDeviceId)) {
      setSelectedDeviceId(devices[0].id);
    }
  }, [devices, selectedDeviceId]);

  const selectedDevice = devices.find((d) => d.id === selectedDeviceId) ?? null;

  // Read config.ini metadata for the selected device to show RAM/GPU & detect slow legacy AVDs
  useEffect(() => {
    let active = true;
    setSelectedIni(null);
    if (!selectedDevice) return;
    studio<Record<string, string>>("resources", selectedDevice.id)
      .then((res) => {
        if (active && res && typeof res === "object") setSelectedIni(res);
      })
      .catch(() => {});
    return () => {
      active = false;
    };
  }, [selectedDevice?.id, selectedDevice?.status]);

  useEffect(() => {
    let active = true;
    setSelectedEmuError(null);
    if (
      !selectedDevice ||
      !["failed", "offline", "unresponsive"].includes(selectedDevice.status)
    ) {
      return;
    }
    studio<{ summary?: string | null }>("emu_log", selectedDevice.id)
      .then((res) => {
        if (active && res && typeof res === "object" && res.summary) {
          setSelectedEmuError(res.summary);
        }
      })
      .catch(() => {});
    return () => {
      active = false;
    };
  }, [selectedDevice?.id, selectedDevice?.status]);

  // Run a single-device operation without blocking other devices!
  const runDeviceOp = async (
    op: string,
    id: string,
    payload: Record<string, unknown> | null = null,
    successLabel?: string,
  ) => {
    if (busyMap[id] && !(op === "stop" && payload?.force)) return;
    const dev = devices.find((d) => d.id === id);
    if (
      op === "delete" &&
      !(await confirm(
        "Permanently delete " + (dev?.display_name || id) + "?",
      ))
    )
      return;

    setBusyMap((prev) => ({ ...prev, [id]: op }));
    try {
      let body = payload;
      if (op === "clone") {
        const names = devices.map((d) => d.display_name);
        body = { name: unique(dev?.display_name || id, names) };
      }
      const res = await task(op, id, body);
      showToast(
        successLabel ||
          (typeof res === "string"
            ? res
            : `${dev?.display_name || id} · ${op} completed`),
        "success",
      );
    } catch (e) {
      showToast(`${dev?.display_name || id}: ${String(e)}`, "error");
    } finally {
      setBusyMap((prev) => {
        const next = { ...prev };
        delete next[id];
        return next;
      });
      setProgressMap((prev) => {
        const next = { ...prev };
        delete next[id];
        return next;
      });
      await loadDevices();
    }
  };

  const handleStart = (id: string, coldBoot = false) =>
    runDeviceOp(
      "start",
      id,
      coldBoot ? { cold_boot: true } : {},
      coldBoot ? "Cold boot launched" : "Emulator launched",
    );

  const handleRestart = (id: string) =>
    runDeviceOp("start", id, { restart: true }, "Emulator restarted");

  const handleStop = (id: string, force = false) =>
    runDeviceOp(
      "stop",
      id,
      force ? { force: true } : {},
      force ? "Emulator force-stopped" : "Emulator stopped",
    );

  const handleDelete = (id: string) =>
    runDeviceOp("delete", id, null, "Device deleted");

  const handleClone = (id: string) =>
    runDeviceOp("clone", id, null, "Device cloned");

  const handleOptimize = async (id: string) => {
    await runDeviceOp("optimize", id, null);
    studio<Record<string, string>>("resources", id)
      .then((res) => res && setSelectedIni(res))
      .catch(() => {});
  };

  // Multi-device batch runner with progress bar
  const runBatch = async (op: string, ids = Array.from(selectedIds)) => {
    if (batchJob || !ids.length) return;
    if (
      op === "delete" &&
      !(await confirm(
        "Permanently delete " + ids.join(", ") + "?",
      ))
    )
      return;
    const apkPath =
      op === "apk"
        ? await open({ filters: [{ name: "APK", extensions: ["apk"] }] })
        : null;
    if (op === "apk" && !apkPath) return;

    cancelBatch.current = false;
    const errors: string[] = [];
    const names = devices.map((d) => d.display_name);

    for (const [i, id] of ids.entries()) {
      if (cancelBatch.current) break;
      const dev = devices.find((d) => d.id === id);
      setBatchJob({
        op,
        done: i,
        total: ids.length,
        current: dev?.display_name || id,
      });
      try {
        if (op === "apk") await invoke("install_apk", { id, apkPath });
        else {
          let payload: Record<string, unknown> | null = null;
          if (op === "clone") {
            const name = unique(dev?.display_name || id, names);
            names.push(name);
            payload = { name };
          }
          await task(op, id, payload);
        }
      } catch (e) {
        errors.push(`${dev?.display_name || id}: ${String(e)}`);
      }
    }

    setBatchJob(null);
    setSelectedIds(new Set());
    setSelectMode(false);
    if (errors.length) showToast(errors.join("\n"), "error");
    else if (!cancelBatch.current)
      showToast(`${"Completed"} (${ids.length})`, "success");
    await loadDevices();
  };

  const handleRootToggle = async (id: string): Promise<boolean> => {
    let ok = false;
    try {
      const msg = await invoke<string>("toggle_root", { id });
      showToast(msg, "success");
      ok = true;
    } catch (e: any) {
      showToast(`Root toggle failed: ${e?.message ?? String(e)}`, "error");
    }
    await loadDevices();
    return ok;
  };

  const handleWritableToggle = async (id: string): Promise<boolean> => {
    let ok = false;
    try {
      const msg = await invoke<string>("toggle_writable_system", { id });
      showToast(msg, "success");
      ok = true;
    } catch (e: any) {
      showToast(
        `System disk toggle failed: ${e?.message ?? String(e)}`,
        "error",
      );
    }
    await loadDevices();
    return ok;
  };

  const handleDropApk = async (id: string, apkPath: string) => {
    setBusyMap((prev) => ({ ...prev, [id]: "apk" }));
    try {
      await invoke("install_apk", { id, apkPath });
      showToast("APK installed", "success");
      await loadDevices();
    } catch (e) {
      showToast(String(e), "error");
    } finally {
      setBusyMap((prev) => {
        const next = { ...prev };
        delete next[id];
        return next;
      });
    }
  };

  const toggleSelect = (id: string, checked: boolean) => {
    setSelectedIds((prev) => {
      const next = new Set(prev);
      if (checked) next.add(id);
      else next.delete(id);
      return next;
    });
  };

  const toggleSelectMode = () => {
    setSelectMode((prev) => !prev);
    setSelectedIds(new Set());
  };

  const selectedList = [...selectedIds];
  const selectedProgress = selectedDevice
    ? progressMap[selectedDevice.id] || null
    : null;
  const selectedBusyOp = selectedDevice ? busyMap[selectedDevice.id] : "";
  const selectedElapsed =
    selectedDevice && bootSince[selectedDevice.id]
      ? Math.max(0, nowSec - bootSince[selectedDevice.id])
      : 0;
  const selectedIsTransitioning =
    !!selectedBusyOp ||
    (selectedDevice &&
      ["starting", "booting", "stopping"].includes(selectedDevice.status));
  const showForceStop =
    !!selectedDevice?.port &&
    (selectedDevice.status === "unresponsive" ||
      selectedDevice.status === "offline" ||
      selectedDevice.status === "stopping" ||
      (selectedDevice.status === "booting" && selectedElapsed >= 20));

  const selectedRamMb = parseNumericIni(selectedIni?.["hw.ramSize"]);
  const selectedGpuDisabled = selectedIni?.["hw.gpu.enabled"] === "no";
  const selectedNeedsOptimize =
    selectedDevice &&
    !selectedDevice.port &&
    selectedIni &&
    ((selectedRamMb > 0 && selectedRamMb < 2048) || selectedGpuDisabled);

  return (
    <div className="app" data-theme={theme}>
      {toast && (
        <div
          className={`toast ${toast.kind}`}
          onClick={() => setToast(null)}
          role="status"
        >
          {toast.kind === "success" ? (
            <CheckCircle2 />
          ) : toast.kind === "error" ? (
            <AlertCircle />
          ) : (
            <Info />
          )}
          <span className="toast-text">{toast.text}</span>
        </div>
      )}

      <div className="app-shell">
        {/* ── Signature Left Icon Rail ── */}
        <nav className="app-rail" aria-label="Primary navigation">
          <div className="rail-brand" title="Soalth 1.0">
            <img src="/icon-32.png" alt="Soalth" className="rail-logo" />
          </div>

          <div className="rail-nav">
            {[List, LayoutGrid, Box].map((Icon, i) => {
              const key = ["devices", "grid", "workspace"][i];
              const label = [
                "Devices",
                "Grid",
                "Workspace",
              ][i];
              return (
                <button
                  key={key}
                  className={`rail-item ${page === key ? "active" : ""}`}
                  onClick={() => go(key)}
                  title={label}
                >
                  <Icon />
                  <span className="rail-label">{label}</span>
                </button>
              );
            })}
          </div>

          <div className="rail-footer">
            <button
              className="rail-util"
              title="Theme"
              onClick={() =>
                paint((localStorage.theme = theme === "dark" ? "light" : "dark"))
              }
            >
              <SunMoon />
            </button>
            <button
              className="rail-util"
              title="Settings"
              onClick={() => setSettingsOpen(true)}
            >
              <Settings />
            </button>
          </div>
        </nav>

        {/* ── Slim Device Column (hidden on Workspace for panoramic canvas) ── */}
        {page !== "workspace" && (
          <aside className="app-sidebar">
            <div className="sidebar-brand-bar">
              <div className="sidebar-brand-title">
                <h1>Soalth</h1>
                <span className="sidebar-version">1.0</span>
              </div>
              <button
                className="btn-primary btn-sm"
                onClick={() => setWizardOpen(true)}
              >
                <Plus />
                {"New device"}
              </button>
            </div>

            <div className="sidebar-search">
              <div className="search-input-wrap">
                <Search />
                <input
                  id="search"
                  placeholder={"Search devices…"}
                  value={query}
                  onChange={(e) => filter(e.target.value)}
                />
              </div>
              <StatusFilter value={status} devices={devices} onChange={only} />
            </div>

            <div className="sidebar-header">
              <h2>
                {devices.filter((d) => d.port).length} / {devices.length}{" "}
                {"active"}
              </h2>
              <button className="btn-ghost btn-sm" onClick={toggleSelectMode}>
                {selectMode ? "Cancel" : "Select"}
              </button>
            </div>

            <div className="sidebar-device-list">
              {devices.length === 0 ? (
                <div className="sidebar-empty">
                  <Smartphone />
                  <p>{"Your library is empty."}</p>
                </div>
              ) : visible.length === 0 ? (
                <div className="sidebar-empty">
                  {"No matching devices"}
                </div>
              ) : (
                visible.map((d) => (
                  <DeviceCard
                    key={d.id}
                    device={d}
                    favorite={!!pref[d.id]?.favorite}
                    progress={progressMap[d.id] || null}
                    busy={!!busyMap[d.id]}
                    onStart={(id) => handleStart(id, false)}
                    onStop={(id) => handleStop(id, false)}
                    onDelete={handleDelete}
                    onClone={handleClone}
                    onDropApk={handleDropApk}
                    selectMode={selectMode}
                    selected={selectedIds.has(d.id)}
                    isActive={d.id === selectedDeviceId}
                    onSelect={toggleSelect}
                    onClick={() => {
                      if (!selectMode) {
                        setSelectedDeviceId(d.id);
                        go("devices");
                      } else toggleSelect(d.id, !selectedIds.has(d.id));
                    }}
                  />
                ))
              )}

              {externalAvds.length > 0 && (
                <div className="external-avd-group">
                  <div className="external-avd-header">
                    <span>External AVDs</span>
                    <span className="external-avd-count">
                      {externalAvds.length}
                    </span>
                  </div>
                  {externalAvds.map((ext) => (
                    <div
                      key={ext.avd_name}
                      className={`external-avd-card ${ext.port > 0 ? "is-running" : ""}`}
                    >
                      <div className="external-avd-meta">
                        <span
                          className={`status-dot ${ext.port > 0 ? "running" : "stopped"}`}
                        />
                        <strong className="external-avd-name">
                          {ext.name}
                        </strong>
                        {ext.port > 0 && (
                          <span className="tag-pill">:{ext.port}</span>
                        )}
                      </div>
                      <div className="external-avd-sub">
                        {ext.port > 0
                          ? "Running outside Soalth"
                          : ext.api_level > 0
                            ? `${androidVersion(ext.api_level)} (API ${ext.api_level}) · Unmanaged`
                            : "Unmanaged AVD"}
                      </div>
                      <div className="external-avd-actions">
                        {ext.port > 0 && (
                          <button
                            type="button"
                            className="btn-secondary btn-sm"
                            disabled={extBusy === ext.avd_name}
                            onClick={() => handleStopExternal(ext)}
                          >
                            <Square size={11} /> Stop
                          </button>
                        )}
                        {ext.path && (
                          <button
                            type="button"
                            className="btn-primary btn-sm"
                            disabled={extBusy === ext.avd_name}
                            onClick={() => handleImportExternal(ext)}
                          >
                            <FolderInput size={11} />{" "}
                            {ext.port > 0 ? "Stop & Import" : "Import"}
                          </button>
                        )}
                      </div>
                    </div>
                  ))}
                </div>
              )}
            </div>

            {selectedList.length > 0 && (
              <div className="sidebar-batch-toolbar">
                <span className="batch-count-badge">
                  {selectedList.length} selected
                </span>
                {["start", "stop", "clone", "apk", "delete"].map((op) => (
                  <button
                    key={op}
                    className="btn-batch"
                    onClick={() => runBatch(op)}
                  >
                    {op}
                  </button>
                ))}
              </div>
            )}
          </aside>
        )}

        {/* ── Main Studio Stage ── */}
        <div className="app-stage">
          {batchJob && (
            <div className="batch-job-bar">
              <span className="spinner" />
              <span>
                {batchJob.op} · {batchJob.current} ({batchJob.done + 1}/
                {batchJob.total})
              </span>
              <div className="progress-track">
                <div
                  className="progress-fill"
                  style={{
                    width: `${Math.round(((batchJob.done + 0.5) / batchJob.total) * 100)}%`,
                  }}
                />
              </div>
              <button
                className="btn-secondary btn-sm"
                style={{ marginLeft: "auto" }}
                onClick={() => {
                  cancelBatch.current = true;
                  studio("cancel");
                }}
              >
                {"Cancel"}
              </button>
            </div>
          )}

          <main className="app-panel">
            {page === "workspace" ? (
              <div className="studio-container">
                <div className="workspace-topbar">
                  <div>
                    <h2 className="workspace-title">
                      {"Workspace"}
                    </h2>
                    <p className="workspace-sub">
                      SDK tools, system images, backups & storage recovery
                    </p>
                  </div>
                  <button
                    className="btn-primary btn-sm"
                    onClick={() => setWizardOpen(true)}
                  >
                    <Plus />
                    {"New device"}
                  </button>
                </div>
                <Library
                  key={sdkRevision}
                  refresh={loadDevices}
                  settings={() => setSettingsOpen(true)}
                />
              </div>
            ) : page === "grid" ? (
              <div className="studio-container">
                <div className="workspace-topbar">
                  <div>
                    <h2 className="workspace-title">
                      {"Live Wall"}
                    </h2>
                    <p className="workspace-sub">
                      {visible.length} devices ·{" "}
                      {visible.filter((d) => d.status === "running").length}{" "}
                      live
                    </p>
                  </div>
                </div>
                <div className="grid">
                  {visible.length === 0 && (
                    <p>{"No matching devices"}</p>
                  )}
                  {visible.map((d) => (
                    <article key={d.id}>
                      <div
                        className="tools"
                        style={{ justifyContent: "space-between" }}
                      >
                        <button
                          className="btn-ghost btn-sm"
                          onClick={() => {
                            setSelectedDeviceId(d.id);
                            go("devices");
                          }}
                        >
                          <span
                            className={`status-dot ${statusBadgeKind(d.status)}`}
                          />
                          {d.display_name}
                        </button>
                        <button
                          className="btn-secondary btn-sm"
                          onClick={() =>
                            d.port ? handleStop(d.id) : handleStart(d.id)
                          }
                        >
                          {d.port ? "Stop" : "Start"}
                        </button>
                      </div>
                      {d.status === "running" ? (
                        <Screen id={d.id} compact port={d.port} />
                      ) : (
                        <p>{d.status}</p>
                      )}
                    </article>
                  ))}
                </div>
              </div>
            ) : !selectedDevice ? (
              <div className="empty-stage">
                <div className="empty-card">
                  <div className="empty-eyebrow">
                    <span className="empty-mark" aria-hidden="true" />
                    <span className="empty-tag">SOALTH STUDIO // RUNTIME READY</span>
                    <kbd className="empty-kbd">Ctrl + N</kbd>
                  </div>

                  <div className="empty-hero">
                    <h2>Initialize your first Android runtime.</h2>
                    <p>
                      Provision isolated virtual hardware with native GPU
                      acceleration, parallel 8-thread ROM downloads, and
                      deterministic process control.
                    </p>
                  </div>

                  {externalAvds.length > 0 && (
                    <div className="external-avd-banner">
                      <div className="external-avd-banner-head">
                        <AlertTriangle size={14} />
                        <strong>
                          {externalAvds.some((e) => e.port > 0)
                            ? "External emulator running outside Soalth"
                            : "Unmanaged AVDs found in ~/.android/avd"}
                        </strong>
                      </div>
                      <p className="external-avd-banner-desc">
                        Import into Soalth to manage them here with 60 FPS GPU display, accurate touch, and synchronized MCP control.
                      </p>
                      <div className="external-avd-banner-list">
                        {externalAvds.map((ext) => (
                          <div key={ext.avd_name} className="external-avd-row">
                            <span
                              className={`status-dot ${ext.port > 0 ? "running" : "stopped"}`}
                            />
                            <span className="external-avd-row-name">
                              {ext.name}
                            </span>
                            <span className="external-avd-row-meta">
                              {ext.port > 0
                                ? `emulator-${ext.port} · ${ext.status}`
                                : ext.api_level > 0
                                  ? `${androidVersion(ext.api_level)} (API ${ext.api_level})`
                                  : "AVD"}
                            </span>
                            <div className="external-avd-row-btns">
                              {ext.port > 0 && (
                                <button
                                  type="button"
                                  className="btn-secondary btn-sm"
                                  disabled={extBusy === ext.avd_name}
                                  onClick={() => handleStopExternal(ext)}
                                >
                                  Stop
                                </button>
                              )}
                              {ext.path && (
                                <button
                                  type="button"
                                  className="btn-primary btn-sm"
                                  disabled={extBusy === ext.avd_name}
                                  onClick={() => handleImportExternal(ext)}
                                >
                                  {ext.port > 0
                                    ? "Stop & Import"
                                    : "Import to Soalth"}
                                </button>
                              )}
                            </div>
                          </div>
                        ))}
                      </div>
                    </div>
                  )}

                  <div className="empty-actions">
                    <button
                      className="btn-primary"
                      onClick={() => setWizardOpen(true)}
                    >
                      <Plus />
                      {"New device"}
                    </button>
                    <button
                      className="btn-secondary"
                      onClick={() => go("workspace")}
                    >
                      <FolderInput />
                      {"Import backup or AVD"}
                    </button>
                    <button
                      className="btn-ghost"
                      onClick={() => go("workspace")}
                    >
                      <Box />
                      {"Open SDK Workspace"}
                    </button>
                  </div>

                  <div className="empty-specs">
                    <div className="empty-spec-item">
                      <div className="empty-spec-head">
                        <span className="empty-spec-num">01</span>
                        <Cpu />
                      </div>
                      <strong>Hardware Profiles</strong>
                      <span>
                        Flagship &amp; tablet presets tuned with 3–4 GB RAM and
                        GPU auto-acceleration.
                      </span>
                    </div>
                    <div className="empty-spec-item">
                      <div className="empty-spec-head">
                        <span className="empty-spec-num">02</span>
                        <Zap />
                      </div>
                      <strong>8-Thread ROM Engine</strong>
                      <span>
                        Parallel HTTP range downloads with live throughput and
                        shared SDK image cache.
                      </span>
                    </div>
                    <div className="empty-spec-item">
                      <div className="empty-spec-head">
                        <span className="empty-spec-num">03</span>
                        <ShieldCheck />
                      </div>
                      <strong>Zero-Hang Lifecycle</strong>
                      <span>
                        Automatic stale-lock cleanup, instant force-stop, and
                        direct ADB shell access.
                      </span>
                    </div>
                  </div>
                </div>
              </div>
            ) : (
              <div className="panel-device" key={selectedDevice.id}>
                {/* ── Sticky Device Command Header ── */}
                <div className="panel-device-hero">
                  <div className="panel-device-info">
                    <div className="panel-device-name">
                      <span>{selectedDevice.display_name}</span>
                      <span
                        className={`status-badge ${statusBadgeKind(selectedDevice.status)}`}
                      >
                        <span
                          className={`status-dot ${statusBadgeKind(selectedDevice.status)}`}
                        />
                        {selectedDevice.status}
                      </span>
                    </div>
                    <div className="panel-device-meta">
                      <span>
                        {selectedDevice.fingerprint_profile ||
                          selectedDevice.profile ||
                          "Standard"}
                      </span>
                      <span className="meta-sep">/</span>
                      <span>
                        {androidVersion(selectedDevice.api_level)} (API{" "}
                        {selectedDevice.api_level})
                      </span>
                      {selectedRamMb > 0 && (
                        <>
                          <span className="meta-sep">/</span>
                          <span className="tag-pill">{selectedRamMb} MB</span>
                        </>
                      )}
                      {selectedIni && (
                        <>
                          <span className="meta-sep">/</span>
                          <span className="tag-pill">
                            GPU{" "}
                            {selectedGpuDisabled
                              ? "off"
                              : selectedIni["hw.gpu.mode"] || "auto"}
                          </span>
                        </>
                      )}
                      {selectedDevice.port > 0 && (
                        <>
                          <span className="meta-sep">/</span>
                          <span className="tag-pill">
                            :{selectedDevice.port}
                          </span>
                        </>
                      )}
                      {selectedDevice.root_enabled && (
                        <>
                          <span className="meta-sep">/</span>
                          <span className="tag-pill">rooted</span>
                        </>
                      )}
                      {selectedDevice.writable_system && (
                        <>
                          <span className="meta-sep">/</span>
                          <span className="tag-pill">rw</span>
                        </>
                      )}
                    </div>
                  </div>

                  <div className="panel-device-actions">
                    {selectedDevice.port ? (
                      <>
                        <button
                          className="btn-secondary btn-sm"
                          onClick={() =>
                            invoke("open_display_window", {
                              id: selectedDevice.id,
                            }).catch((e) => showToast(String(e), "error"))
                          }
                          title="Open or focus detached Android display window"
                        >
                          <ExternalLink />
                          Display Window
                        </button>
                        <button
                          className="btn-secondary btn-sm"
                          disabled={selectedBusyOp === "stop"}
                          onClick={() => handleStop(selectedDevice.id, false)}
                        >
                          <Square />
                          {"Stop"}
                        </button>
                        {showForceStop && (
                          <>
                            {(selectedDevice.status === "offline" ||
                              selectedDevice.status === "unresponsive") && (
                              <button
                                className="btn-secondary btn-sm"
                                disabled={!!selectedBusyOp}
                                onClick={() => handleRestart(selectedDevice.id)}
                                title="Force stop and relaunch this emulator cleanly"
                              >
                                <RotateCcw />
                                Restart
                              </button>
                            )}
                            <button
                              className="btn-danger btn-sm"
                              onClick={() => handleStop(selectedDevice.id, true)}
                              title="Force kill emulator & QEMU process tree immediately"
                            >
                              <OctagonX />
                              Force Stop
                            </button>
                          </>
                        )}
                      </>
                    ) : (
                      <>
                        <button
                          className="btn-primary btn-sm"
                          disabled={!!selectedBusyOp}
                          onClick={() => handleStart(selectedDevice.id, false)}
                        >
                          <Play />
                          {"Start"}
                        </button>
                        <button
                          className="btn-secondary btn-sm"
                          disabled={!!selectedBusyOp}
                          onClick={() => handleStart(selectedDevice.id, true)}
                          title="Cold Boot (bypass Quick Boot snapshot)"
                        >
                          <RotateCcw />
                          Cold Boot
                        </button>
                      </>
                    )}
                    <button
                      className="btn-ghost btn-sm"
                      disabled={!!selectedDevice.port || !!selectedBusyOp}
                      onClick={() => handleClone(selectedDevice.id)}
                      title={"Clone"}
                    >
                      <Copy />
                      {"Clone"}
                    </button>
                    <button
                      className="btn-danger btn-sm"
                      disabled={!!selectedDevice.port || !!selectedBusyOp}
                      onClick={() => handleDelete(selectedDevice.id)}
                      title={"Delete"}
                    >
                      <Trash2 />
                      {"Delete"}
                    </button>
                  </div>
                </div>

                {/* ── Segmented Studio Sub-Nav ── */}
                <div className="studio-subbar">
                  <div className="tabs">
                    {[Layers, SlidersHorizontal, Monitor, Terminal, Images].map(
                      (Icon, i) => (
                        <button
                          key={i}
                          onClick={() => view(i)}
                          className={tab === i ? "active" : ""}
                        >
                          <Icon />
                          {
                            [
                              "Overview",
                              "Manage",
                              "Display",
                              "Developer",
                              "Captures",
                            ][i]
                          }
                        </button>
                      ),
                    )}
                  </div>

                  {selectedDevice.status === "running" && (
                    <Metrics id={selectedDevice.id} />
                  )}
                </div>

                {/* ── Live Status & Config Health Strips ── */}
                {selectedIsTransitioning && (
                  <div className="op-banner">
                    <div className="op-banner-row">
                      <span className="op-banner-stage">
                        <span className="spinner" />
                        {selectedProgress?.stage ||
                          (selectedDevice.status === "booting"
                            ? "Booting Android…"
                            : selectedDevice.status === "starting"
                              ? "Starting emulator…"
                              : selectedDevice.status === "stopping"
                                ? "Stopping emulator…"
                                : `${selectedBusyOp} in progress…`)}
                      </span>
                      <span className="op-banner-meta">
                        {selectedProgress?.percent != null
                          ? `${selectedProgress.percent}%`
                          : selectedElapsed > 0
                            ? `${selectedElapsed}s`
                            : ""}
                      </span>
                    </div>
                    <div className="progress-track lg">
                      <div
                        className={`progress-fill ${
                          selectedProgress?.percent != null
                            ? ""
                            : "indeterminate"
                        }`}
                        style={
                          selectedProgress?.percent != null
                            ? { width: `${selectedProgress.percent}%` }
                            : undefined
                        }
                      />
                    </div>
                  </div>
                )}

                {selectedNeedsOptimize && (
                  <div className="health-banner">
                    <span className="health-banner-text">
                      <AlertTriangle />
                      <span>
                        This device uses{" "}
                        {selectedRamMb > 0 && selectedRamMb < 2048
                          ? `${selectedRamMb} MB RAM`
                          : ""}
                        {selectedRamMb > 0 &&
                        selectedRamMb < 2048 &&
                        selectedGpuDisabled
                          ? " and "
                          : ""}
                        {selectedGpuDisabled
                          ? "CPU software rendering (GPU off)"
                          : ""}
                        , which causes slow boot & timeouts.
                      </span>
                    </span>
                    <button
                      className="btn-warning btn-sm"
                      onClick={() => handleOptimize(selectedDevice.id)}
                    >
                      <Zap /> Optimize Config
                    </button>
                  </div>
                )}

                {/* ── Tab Canvas ── */}
                <div className="studio-body">
                  {tab === 4 ? (
                    <Gallery id={selectedDevice.id} />
                  ) : tab === 1 ? (
                    <Manage
                      device={selectedDevice}
                      pref={pref[selectedDevice.id] || {}}
                      refresh={loadDevices}
                    />
                  ) : tab > 1 ? (
                    selectedDevice.status !== "running" ? (
                      <div className="offline-state">
                        {["starting", "booting", "stopping"].includes(
                          selectedDevice.status,
                        ) ? (
                          <>
                            <span className="spinner" />
                            <small>
                              {selectedDevice.status === "stopping"
                                ? "Stopping emulator…"
                                : selectedDevice.status === "starting"
                                  ? "Starting emulator…"
                                  : "Booting Android…"}
                            </small>
                          </>
                        ) : selectedDevice.port > 0 &&
                          ["offline", "unresponsive"].includes(
                            selectedDevice.status,
                          ) ? (
                          <>
                            <small>
                              Device is {selectedDevice.status} on :
                              {selectedDevice.port}.
                            </small>
                            {selectedEmuError && (
                              <div className="dw-boot-error">
                                {selectedEmuError}
                              </div>
                            )}
                            <div className="dw-boot-actions">
                              <button
                                className="btn-primary btn-sm"
                                disabled={!!selectedBusyOp}
                                onClick={() => handleRestart(selectedDevice.id)}
                              >
                                <RotateCcw /> Restart device
                              </button>
                              <button
                                className="btn-danger btn-sm"
                                disabled={!!selectedBusyOp}
                                onClick={() =>
                                  handleStop(selectedDevice.id, true)
                                }
                              >
                                <OctagonX /> Force Stop
                              </button>
                            </div>
                          </>
                        ) : (
                          <>
                            <small>
                              {selectedDevice.status === "failed"
                                ? "Emulator failed to start."
                                : "Start the device to continue."}
                            </small>
                            {selectedEmuError && (
                              <div className="dw-boot-error">
                                {selectedEmuError}
                              </div>
                            )}
                          </>
                        )}
                      </div>
                    ) : tab === 2 ? (
                      <Screen id={selectedDevice.id} port={selectedDevice.port} />
                    ) : (
                      <Tools id={selectedDevice.id} />
                    )
                  ) : (
                    /* Asymmetric 2-Column Overview Studio: Identity left, Command Deck + Proxy right */
                    <div className="overview-grid">
                      <section className="studio-col-main">
                        <div className="panel-section">
                          <div className="panel-section-title">
                            {"Device Identity"}
                          </div>
                          <DeviceIdentityPanel
                            device_id={selectedDevice.id}
                            device_status={selectedDevice.status}
                            current_profile={
                              selectedDevice.fingerprint_profile ?? undefined
                            }
                          />
                        </div>
                      </section>

                      <aside className="studio-col-dock">
                        <div className="panel-section">
                          <div className="panel-section-title">
                            {"Command Deck"}
                          </div>
                          <fieldset
                            disabled={selectedDevice.status !== "running"}
                          >
                            <QuickActions
                              device_id={selectedDevice.id}
                              device_port={selectedDevice.port || undefined}
                              onOpenFiles={() =>
                                setFileExplorerDeviceId(selectedDevice.id)
                              }
                              rootEnabled={selectedDevice.root_enabled}
                              writableSystem={selectedDevice.writable_system}
                              onRootToggle={() =>
                                handleRootToggle(selectedDevice.id)
                              }
                              onWritableToggle={() =>
                                handleWritableToggle(selectedDevice.id)
                              }
                            />
                          </fieldset>
                        </div>

                        <div className="panel-section">
                          <div className="panel-section-title">
                            Network & Proxy
                          </div>
                          <ProxyCard
                            device_id={selectedDevice.id}
                            device_status={selectedDevice.status}
                            rootEnabled={selectedDevice.root_enabled}
                          />
                        </div>
                      </aside>
                    </div>
                  )}
                </div>
              </div>
            )}
          </main>
        </div>
      </div>

      <CreateWizard
        isOpen={wizardOpen}
        onClose={() => setWizardOpen(false)}
        onCreated={async () => {
          setWizardOpen(false);
          go("devices");
          await loadDevices();
        }}
        onRepaired={() => refreshSdk((n) => n + 1)}
        onSetup={() => {
          setWizardOpen(false);
          go("workspace");
        }}
      />

      {fileExplorerDeviceId && (
        <FileExplorer
          device_id={fileExplorerDeviceId}
          onClose={() => setFileExplorerDeviceId(null)}
        />
      )}

      {settingsOpen && (
        <SettingsPanel
          onClose={() => {
            setSettingsOpen(false);
            if (page === "workspace") go("devices");
          }}
          onChanged={() => {
            refreshSdk((n) => n + 1);
            loadDevices();
          }}
        />
      )}
    </div>
  );
}
