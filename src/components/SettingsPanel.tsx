import { notify, studio, tagDisplayName } from "../workspace";
import { useState, useEffect } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { open, confirm } from "@tauri-apps/plugin-dialog";
import {
  X,
  Check,
  FolderOpen,
  Trash2,
  AlertTriangle,
  Download,
} from "lucide-react";

interface Config {
  sdk_path: string | null;
  devices_dir: string;
  api_server_port: number;
  default_headless: boolean;
  auto_start_api: boolean;
  default_api_level: number;
  default_abi: string;
  default_tag: string;
}

interface DataCleanupPlan {
  platform: "windows" | "macos" | "linux";
  runningDevices: number;
  androidStudioDetected: boolean;
  items: {
    devices: {
      exists: boolean;
      path: string;
      bytes: number;
      count: number;
      avdPointers: number;
    };
    appData: {
      exists: boolean;
      paths: string[];
      bytes: number;
    };
    systemImages: {
      exists: boolean;
      path: string;
      bytes: number;
      count: number;
    };
    androidSdk: {
      exists: boolean;
      path: string;
      bytes: number;
      sharedWarning: boolean;
    };
  };
}

interface DataCleanupResult {
  removed: string[];
  warnings: string[];
}

interface Props {
  onClose: () => void;
  onChanged?: () => void;
}

const API_LEVELS = [
  { value: 38, label: "Android 18 Beta (API 38)" },
  { value: 37, label: "Android 17 (API 37)" },
  { value: 36, label: "Android 16 (API 36)" },
  { value: 35, label: "Android 15 (API 35)" },
  { value: 34, label: "Android 14 (API 34)" },
  { value: 33, label: "Android 13 (API 33)" },
  { value: 32, label: "Android 12L (API 32)" },
  { value: 31, label: "Android 12 (API 31)" },
  { value: 30, label: "Android 11 (API 30)" },
  { value: 29, label: "Android 10 (API 29)" },
];

const ABI_OPTIONS = ["x86_64", "arm64-v8a", "x86", "armeabi-v7a"];
const TAG_OPTIONS = [
  "google_apis",
  "google_apis_playstore",
  "google_apis_ps16k",
  "google_apis_playstore_ps16k",
  "google_atd",
  "android-tv",
  "default",
];

function formatBytes(bytes: number): string {
  if (!bytes || bytes <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let idx = 0;
  while (value >= 1024 && idx < units.length - 1) {
    value /= 1024;
    idx++;
  }
  return `${value >= 100 || idx === 0 ? value.toFixed(0) : value.toFixed(2)} ${units[idx]}`;
}

export default function SettingsPanel({ onClose, onChanged }: Props) {
  const [config, setConfig] = useState<Config | null>(null);
  const [saving, setSaving] = useState(false);
  const [saved, setSaved] = useState(false);
  const [error, setError] = useState("");

  // 1-click SDK install state inside Settings
  const [sdkInstalling, setSdkInstalling] = useState(false);
  const [sdkInstallLine, setSdkInstallLine] = useState("");
  const [sdkInstallPct, setSdkInstallPct] = useState<number | null>(null);

  // Delete All Data modal state
  const [deleteOpen, setDeleteOpen] = useState(false);
  const [planLoading, setPlanLoading] = useState(false);
  const [plan, setPlan] = useState<DataCleanupPlan | null>(null);
  const [planError, setPlanError] = useState("");
  const [deleting, setDeleting] = useState(false);
  const [deleteResult, setDeleteResult] = useState<DataCleanupResult | null>(
    null,
  );

  const [optStop, setOptStop] = useState(true);
  const [optDevices, setOptDevices] = useState(true);
  const [optAppData, setOptAppData] = useState(true);
  const [optImages, setOptImages] = useState(true);
  const [optSdk, setOptSdk] = useState(true);

  useEffect(() => {
    invoke<Config>("get_config")
      .then(setConfig)
      .catch((e) => setError(String(e)));
  }, []);

  const applyPlanDefaults = (p: DataCleanupPlan) => {
    setOptStop(true);
    setOptDevices(true);
    setOptAppData(true);
    setOptImages(p.items.systemImages.exists);
    setOptSdk(p.items.androidSdk.exists && !p.androidStudioDetected);
  };

  const openDeleteModal = async () => {
    setDeleteOpen(true);
    setPlanLoading(true);
    setPlanError("");
    setDeleteResult(null);
    try {
      const p = await studio<DataCleanupPlan>("uninstall_plan");
      setPlan(p);
      applyPlanDefaults(p);
    } catch (e) {
      setPlanError(String(e));
    } finally {
      setPlanLoading(false);
    }
  };

  const handleSelectAll = () => {
    if (!plan) return;
    setOptStop(true);
    setOptDevices(true);
    setOptAppData(true);
    setOptImages(plan.items.systemImages.exists);
    setOptSdk(plan.items.androidSdk.exists);
  };

  const estimatedBytes = plan
    ? (optDevices ? plan.items.devices.bytes : 0) +
      (optAppData ? plan.items.appData.bytes : 0) +
      (optSdk
        ? plan.items.androidSdk.bytes
        : optImages
          ? plan.items.systemImages.bytes
          : 0)
    : 0;

  const nothingSelected =
    !optStop && !optDevices && !optAppData && !optImages && !optSdk;

  const handleRunDeleteData = async () => {
    if (!plan || deleting || nothingSelected) return;
    const summaryParts: string[] = [];
    if (optDevices) summaryParts.push("Soalth virtual devices");
    if (optAppData) summaryParts.push("Soalth settings, profiles & cache");
    if (optSdk) summaryParts.push("the entire Android SDK");
    else if (optImages) summaryParts.push("cached Android system images");

    const sizeNote =
      estimatedBytes > 0 ? ` (${formatBytes(estimatedBytes)})` : "";
    const promptText =
      summaryParts.length > 0
        ? `Are you sure you want to permanently delete ${summaryParts.join(", ")}${sizeNote}?\n\nThis action cannot be undone.`
        : "Stop all running emulators and ADB?";

    if (!(await confirm(promptText))) return;

    setDeleting(true);
    setPlanError("");
    try {
      const res = await studio<DataCleanupResult>("clean_uninstall", "", {
        stopEmulators: optStop,
        removeDevices: optDevices,
        removeAppData: optAppData,
        removeSystemImages: optImages || optSdk,
        removeAndroidSdk: optSdk,
      });
      setDeleteResult(res);
      notify("Selected data deleted", "success");
      onChanged?.();
      invoke<Config>("get_config")
        .then(setConfig)
        .catch(() => {});
      studio<DataCleanupPlan>("uninstall_plan")
        .then(setPlan)
        .catch(() => {});
    } catch (e) {
      setPlanError(String(e));
    } finally {
      setDeleting(false);
    }
  };

  const handleInstallSdk = async () => {
    if (!config || sdkInstalling) return;
    const targetPath = config.sdk_path?.trim() || "";
    const destLabel = targetPath || "the default Android SDK folder";
    if (
      !(await confirm(
        `Download and install Android SDK (command-line tools, platform-tools, emulator) to ${destLabel} and accept the Android SDK license terms?`,
      ))
    ) {
      return;
    }

    let unlisten: UnlistenFn | null = null;
    if (
      "__TAURI_INTERNALS__" in window &&
      "transformCallback" in (window as any).__TAURI_INTERNALS__
    ) {
      unlisten = await listen<{ package: string; line: string }>(
        "download-progress",
        (ev) => {
          const m = ev.payload.line.match(/(\d+)%/);
          if (m) setSdkInstallPct(parseInt(m[1], 10));
          setSdkInstallLine(ev.payload.line);
        },
      );
    }

    setSdkInstalling(true);
    setSdkInstallLine("Installing Android SDK…");
    setSdkInstallPct(null);
    setError("");
    try {
      const res = await studio<{ sdkPath?: string; installed?: string[] }>(
        "install_sdk",
        "",
        targetPath ? { path: targetPath } : {},
      );
      if (res?.sdkPath) {
        setConfig((prev) =>
          prev ? { ...prev, sdk_path: res.sdkPath || prev.sdk_path } : prev,
        );
      }
      notify("Android SDK installed", "success");
      onChanged?.();
    } catch (e) {
      setError(String(e));
      notify(String(e), "error");
    } finally {
      unlisten?.();
      setSdkInstalling(false);
      setSdkInstallLine("");
      setSdkInstallPct(null);
    }
  };

  const handleSave = async () => {
    if (!config) return;
    setSaving(true);
    setError("");
    try {
      await invoke("update_config", {
        sdkPath: config.sdk_path || "",
        devicesDir: config.devices_dir,
        apiServerPort: config.api_server_port,
        defaultHeadless: config.default_headless,
        autoStartApi: config.auto_start_api,
        defaultApiLevel: config.default_api_level,
        defaultAbi: config.default_abi,
        defaultTag: config.default_tag,
      });
      setSaved(true);
      notify("Settings saved", "success");
      onChanged?.();
      setTimeout(() => setSaved(false), 2000);
    } catch (e) {
      setError(String(e));
    } finally {
      setSaving(false);
    }
  };

  const handleBrowseSdk = async () => {
    try {
      const path = await open({
        directory: true,
        title: "Select Android SDK Folder",
      });
      if (path && config) {
        setConfig({ ...config, sdk_path: path as string });
      }
    } catch (e) {
      setError(String(e));
    }
  };

  return (
    <div
      className="settings-overlay"
      onClick={(e) => {
        if (e.target === e.currentTarget && !deleting && !sdkInstalling) {
          onClose();
        }
      }}
    >
      <div className="settings-panel">
        <div className="settings-header">
          <h2>{"Settings"}</h2>
          <button
            className="settings-close-btn"
            onClick={onClose}
            disabled={deleting || sdkInstalling}
            aria-label="Close settings"
          >
            <X />
          </button>
        </div>

        <div className="settings-body">
          {!config ? (
            <div className="status-msg">
              <span className="spinner" /> {"Loading…"}
            </div>
          ) : (
            <>
              {error && <div className="error-msg">{error}</div>}

              <div className="settings-group">
                <div className="settings-group-title">Android SDK</div>
                <div className="settings-field">
                  <label>{"SDK Path"}</label>
                  <div className="settings-field-row">
                    <input
                      type="text"
                      value={config.sdk_path || ""}
                      onChange={(e) =>
                        setConfig({
                          ...config,
                          sdk_path: e.target.value || null,
                        })
                      }
                      disabled={sdkInstalling}
                      placeholder="Auto-detected (ANDROID_HOME)"
                    />
                    <button
                      type="button"
                      className="btn-secondary"
                      onClick={handleBrowseSdk}
                      disabled={sdkInstalling}
                    >
                      <FolderOpen /> {"Browse"}
                    </button>
                  </div>
                  <div className="settings-sdk-actions">
                    <button
                      type="button"
                      className="btn-primary btn-sm"
                      onClick={handleInstallSdk}
                      disabled={sdkInstalling}
                    >
                      <Download size={13} />{" "}
                      {sdkInstalling ? "Installing…" : "Install SDK"}
                    </button>
                    <span className="settings-hint">
                      {
                        "Auto-downloads CLI tools, ADB & emulator into the folder above (or default SDK path)."
                      }
                    </span>
                  </div>
                  {sdkInstalling && (
                    <div className="settings-sdk-progress">
                      <div className="op-banner-row">
                        <span className="op-banner-stage">
                          <span className="spinner" /> {sdkInstallLine}
                        </span>
                        <span className="op-banner-meta">
                          {sdkInstallPct !== null ? `${sdkInstallPct}%` : ""}
                        </span>
                      </div>
                      <div className="progress-track">
                        <div
                          className={`progress-fill ${sdkInstallPct === null ? "indeterminate" : ""}`}
                          style={
                            sdkInstallPct !== null
                              ? { width: `${sdkInstallPct}%` }
                              : undefined
                          }
                        />
                      </div>
                      <div>
                        <button
                          type="button"
                          className="btn-secondary btn-sm"
                          onClick={() => studio("cancel")}
                        >
                          Cancel
                        </button>
                      </div>
                    </div>
                  )}
                </div>
              </div>

              <div className="settings-group">
                <div className="settings-group-title">
                  {"Default Device Settings"}
                </div>
                <div className="settings-field">
                  <label>{"API Level"}</label>
                  <select
                    value={config.default_api_level}
                    onChange={(e) =>
                      setConfig({
                        ...config,
                        default_api_level: parseInt(e.target.value, 10),
                      })
                    }
                  >
                    {API_LEVELS.map((l) => (
                      <option key={l.value} value={l.value}>
                        {l.label}
                      </option>
                    ))}
                  </select>
                </div>
                <div className="profile-form-row">
                  <div className="settings-field">
                    <label>ABI</label>
                    <select
                      value={config.default_abi}
                      onChange={(e) =>
                        setConfig({ ...config, default_abi: e.target.value })
                      }
                    >
                      {ABI_OPTIONS.map((a) => (
                        <option key={a} value={a}>
                          {a}
                        </option>
                      ))}
                    </select>
                  </div>
                  <div className="settings-field">
                    <label>Tag</label>
                    <select
                      value={config.default_tag}
                      onChange={(e) =>
                        setConfig({ ...config, default_tag: e.target.value })
                      }
                    >
                      {TAG_OPTIONS.map((tagOpt) => (
                        <option key={tagOpt} value={tagOpt}>
                          {tagDisplayName(tagOpt)}
                        </option>
                      ))}
                    </select>
                  </div>
                </div>
              </div>

              <div className="settings-group">
                <div className="settings-group-title">Behavior</div>
                <div className="settings-field settings-field-toggle">
                  <label>Start devices headless by default</label>
                  <button
                    type="button"
                    role="switch"
                    aria-checked={config.default_headless}
                    aria-label="Start devices headless by default"
                    className={`settings-toggle ${config.default_headless ? "on" : "off"}`}
                    onClick={() =>
                      setConfig({
                        ...config,
                        default_headless: !config.default_headless,
                      })
                    }
                  />
                </div>
                <div className="settings-field settings-field-toggle">
                  <label>{"Auto-start API server"}</label>
                  <button
                    type="button"
                    role="switch"
                    aria-checked={config.auto_start_api}
                    aria-label="Auto-start API server"
                    className={`settings-toggle ${config.auto_start_api ? "on" : "off"}`}
                    onClick={() =>
                      setConfig({
                        ...config,
                        auto_start_api: !config.auto_start_api,
                      })
                    }
                  />
                </div>
              </div>

              <div className="settings-group">
                <div className="settings-group-title">{"Advanced"}</div>
                <div className="settings-field">
                  <label>{"Devices Directory"}</label>
                  <input
                    type="text"
                    value={config.devices_dir}
                    onChange={(e) =>
                      setConfig({ ...config, devices_dir: e.target.value })
                    }
                  />
                  <span className="settings-hint">
                    {"Where AVD data is stored (requires restart)"}
                  </span>
                </div>
                <div className="settings-field">
                  <label>{"API Server Port"}</label>
                  <input
                    type="number"
                    value={config.api_server_port}
                    onChange={(e) =>
                      setConfig({
                        ...config,
                        api_server_port: parseInt(e.target.value, 10) || 8080,
                      })
                    }
                    style={{ maxWidth: 140 }}
                  />
                </div>
              </div>

              <div className="settings-group settings-danger-group">
                <div className="settings-group-title">Delete All Data</div>
                <p className="settings-hint">
                  Permanently delete Soalth virtual devices, settings, cache,
                  cached system images, and optionally the Android SDK.
                </p>
                <button
                  type="button"
                  className="btn-secondary settings-uninstall-trigger"
                  onClick={openDeleteModal}
                  disabled={sdkInstalling}
                >
                  <Trash2 size={13} />
                  Delete All Data
                </button>
              </div>
            </>
          )}
        </div>

        <div className="settings-footer">
          <div>
            {saved && (
              <span className="settings-saved">
                <Check size={14} style={{ verticalAlign: "middle" }} /> Saved
              </span>
            )}
          </div>
          <button
            className="btn-primary"
            onClick={handleSave}
            disabled={saving || !config || sdkInstalling}
          >
            {saving ? "Saving…" : "Save Settings"}
          </button>
        </div>
      </div>

      {deleteOpen && (
        <div
          className="uninstall-backdrop"
          onClick={(e) => {
            if (e.target === e.currentTarget && !deleting) {
              setDeleteOpen(false);
            }
          }}
        >
          <div
            className="modal uninstall-modal"
            role="dialog"
            aria-modal="true"
            aria-label="Delete All Data"
          >
            <div className="modal-header">
              <h2>Delete All Data</h2>
              <button
                type="button"
                className="settings-close-btn"
                onClick={() => !deleting && setDeleteOpen(false)}
                disabled={deleting}
                aria-label="Close delete data dialog"
              >
                <X />
              </button>
            </div>

            <div className="modal-body">
              {planLoading ? (
                <div className="status-msg">
                  <span className="spinner" /> Scanning Soalth data & SDK…
                </div>
              ) : planError ? (
                <div className="error-msg">{planError}</div>
              ) : deleteResult ? (
                <div className="uninstall-result">
                  <div className="uninstall-result-title">
                    <Check size={15} />
                    Selected data deleted
                  </div>
                  <ul className="uninstall-result-list">
                    {deleteResult.removed.map((line, i) => (
                      <li key={i}>{line}</li>
                    ))}
                  </ul>
                  {deleteResult.warnings.length > 0 && (
                    <div className="uninstall-warnings">
                      {deleteResult.warnings.map((w, i) => (
                        <div key={i}>{w}</div>
                      ))}
                    </div>
                  )}
                </div>
              ) : plan ? (
                <>
                  <div className="uninstall-toolbar">
                    <span className="uninstall-summary-size">
                      Space to free:{" "}
                      <strong>{formatBytes(estimatedBytes)}</strong>
                    </span>
                    <div className="uninstall-toolbar-links">
                      <button
                        type="button"
                        className="btn-ghost btn-sm"
                        onClick={handleSelectAll}
                        disabled={deleting}
                      >
                        Select all
                      </button>
                      <button
                        type="button"
                        className="btn-ghost btn-sm"
                        onClick={() => applyPlanDefaults(plan)}
                        disabled={deleting}
                      >
                        Defaults
                      </button>
                    </div>
                  </div>

                  <div className="uninstall-list">
                    <label className="uninstall-item">
                      <input
                        type="checkbox"
                        checked={optStop}
                        onChange={(e) => setOptStop(e.target.checked)}
                        disabled={deleting}
                      />
                      <div className="uninstall-item-body">
                        <div className="uninstall-item-head">
                          <span>Stop running emulators & ADB</span>
                          <span className="uninstall-meta-pill">
                            {plan.runningDevices > 0
                              ? `${plan.runningDevices} active`
                              : "Safe"}
                          </span>
                        </div>
                        <div className="uninstall-item-desc">
                          Shuts down QEMU emulators and ADB daemon so no files
                          stay locked.
                        </div>
                      </div>
                    </label>

                    <label className="uninstall-item">
                      <input
                        type="checkbox"
                        checked={optDevices}
                        onChange={(e) => setOptDevices(e.target.checked)}
                        disabled={deleting}
                      />
                      <div className="uninstall-item-body">
                        <div className="uninstall-item-head">
                          <span>
                            Soalth virtual devices ({plan.items.devices.count})
                          </span>
                          <span className="uninstall-size">
                            {formatBytes(plan.items.devices.bytes)}
                          </span>
                        </div>
                        <code className="uninstall-path">
                          {plan.items.devices.path}
                        </code>
                        <div className="uninstall-item-desc">
                          Deletes Soalth AVDs and{" "}
                          <code>soalth_*.ini</code> pointers only. Never touches
                          Android Studio AVDs.
                        </div>
                      </div>
                    </label>

                    <label className="uninstall-item">
                      <input
                        type="checkbox"
                        checked={optAppData}
                        onChange={(e) => setOptAppData(e.target.checked)}
                        disabled={deleting}
                      />
                      <div className="uninstall-item-body">
                        <div className="uninstall-item-head">
                          <span>Soalth settings, profiles & cache</span>
                          <span className="uninstall-size">
                            {formatBytes(plan.items.appData.bytes)}
                          </span>
                        </div>
                        <code className="uninstall-path">
                          {plan.items.appData.paths.join(" · ")}
                        </code>
                        <div className="uninstall-item-desc">
                          Removes config, proxy presets, captures, and cached{" "}
                          <code>scrcpy-server</code>.
                        </div>
                      </div>
                    </label>

                    <label
                      className={`uninstall-item ${!plan.items.systemImages.exists ? "muted" : ""}`}
                    >
                      <input
                        type="checkbox"
                        checked={optSdk || optImages}
                        onChange={(e) => setOptImages(e.target.checked)}
                        disabled={
                          deleting || optSdk || !plan.items.systemImages.exists
                        }
                      />
                      <div className="uninstall-item-body">
                        <div className="uninstall-item-head">
                          <span>
                            Android System Images (
                            {plan.items.systemImages.count})
                          </span>
                          <span className="uninstall-size">
                            {formatBytes(plan.items.systemImages.bytes)}
                          </span>
                        </div>
                        {plan.items.systemImages.path && (
                          <code className="uninstall-path">
                            {plan.items.systemImages.path}
                          </code>
                        )}
                        <div className="uninstall-item-desc">
                          {optSdk
                            ? "Included in Entire Android SDK removal below."
                            : "Frees gigabytes of system images while keeping ADB & Emulator tools."}
                        </div>
                      </div>
                    </label>

                    <label
                      className={`uninstall-item ${!plan.items.androidSdk.exists ? "muted" : ""}`}
                    >
                      <input
                        type="checkbox"
                        checked={optSdk}
                        onChange={(e) => {
                          const checked = e.target.checked;
                          setOptSdk(checked);
                          if (checked && plan.items.systemImages.exists) {
                            setOptImages(true);
                          }
                        }}
                        disabled={deleting || !plan.items.androidSdk.exists}
                      />
                      <div className="uninstall-item-body">
                        <div className="uninstall-item-head">
                          <span>Entire Android SDK</span>
                          <span className="uninstall-size">
                            {formatBytes(plan.items.androidSdk.bytes)}
                          </span>
                        </div>
                        {plan.items.androidSdk.path && (
                          <code className="uninstall-path">
                            {plan.items.androidSdk.path}
                          </code>
                        )}
                        {plan.items.androidSdk.sharedWarning ? (
                          <div className="uninstall-warn-inline">
                            <AlertTriangle size={12} />
                            Android Studio detected — unchecked by default to
                            protect its shared SDK.
                          </div>
                        ) : (
                          <div className="uninstall-item-desc">
                            Removes Emulator, Platform Tools (ADB), and all SDK
                            system images.
                          </div>
                        )}
                      </div>
                    </label>
                  </div>
                </>
              ) : null}
            </div>

            <div className="modal-actions">
              <button
                type="button"
                className="btn-secondary"
                onClick={() => setDeleteOpen(false)}
                disabled={deleting}
              >
                {deleteResult ? "Close" : "Cancel"}
              </button>
              {!deleteResult && (
                <button
                  type="button"
                  className="btn-danger"
                  onClick={handleRunDeleteData}
                  disabled={deleting || planLoading || !plan || nothingSelected}
                >
                  {deleting ? (
                    <>
                      <span className="spinner" /> Deleting…
                    </>
                  ) : (
                    "Delete All Data"
                  )}
                </button>
              )}
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
