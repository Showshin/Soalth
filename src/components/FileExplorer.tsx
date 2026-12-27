
import { useState, useEffect, useCallback } from "react";
import { invoke } from "@tauri-apps/api/core";
import { open } from "@tauri-apps/plugin-dialog";
import {
  Folder,
  FileText,
  ArrowUp,
  Upload,
  Download,
  X,
  FolderOpen,
} from "lucide-react";

interface FileEntry {
  name: string;
  is_dir: boolean;
  size: number;
  permissions: string;
}

interface Props {
  device_id: string;
  onClose: () => void;
}

function formatSize(bytes: number): string {
  if (bytes === 0) return "0 B";
  const units = ["B", "KB", "MB", "GB"];
  const i = Math.floor(Math.log(bytes) / Math.log(1024));
  return `${(bytes / Math.pow(1024, i)).toFixed(i > 0 ? 1 : 0)} ${units[i]}`;
}

export default function FileExplorer({ device_id, onClose }: Props) {
  const [devicePath, setDevicePath] = useState("/sdcard");
  const [deviceEntries, setDeviceEntries] = useState<FileEntry[]>([]);
  const [deviceLoading, setDeviceLoading] = useState(false);
  const [deviceError, setDeviceError] = useState("");

  const [hostPath, setHostPath] = useState("");
  const [hostEntries, setHostEntries] = useState<FileEntry[]>([]);
  const [hostLoading, setHostLoading] = useState(false);
  const [hostError, setHostError] = useState("");

  const [selectedDevice, setSelectedDevice] = useState<string | null>(null);
  const [selectedHost, setSelectedHost] = useState<string | null>(null);

  const [status, setStatus] = useState("");
  const [busyTransfer, setBusyTransfer] = useState(false);

  const showStatus = (msg: string) => {
    setStatus(msg);
    setTimeout(() => setStatus(""), 3500);
  };

  const listDevice = useCallback(
    async (path: string) => {
      setDeviceLoading(true);
      setDeviceError("");
      try {
        const entries = await invoke<FileEntry[]>("list_files", {
          id: device_id,
          path,
        });
        setDeviceEntries(entries);
        setDevicePath(path);
        setSelectedDevice(null);
      } catch (e: any) {
        setDeviceError(String(e));
      } finally {
        setDeviceLoading(false);
      }
    },
    [device_id],
  );

  useEffect(() => {
    listDevice("/sdcard");
  }, [listDevice]);

  const listHost = useCallback(async (path: string) => {
    if (!path) return;
    setHostLoading(true);
    setHostError("");
    try {
      const entries = await invoke<FileEntry[]>("list_host_files", { path });
      setHostEntries(entries);
      setHostPath(path);
      setSelectedHost(null);
    } catch (e: any) {
      setHostError(String(e));
      setHostEntries([]);
    } finally {
      setHostLoading(false);
    }
  }, []);

  const hostNavUp = () => {
    if (!hostPath) return;
    const sep = hostPath.includes("\\") ? "\\" : "/";
    const parent = hostPath.substring(0, hostPath.lastIndexOf(sep)) || sep;
    if (parent !== hostPath) listHost(parent);
  };

  const hostNavInto = (entry: FileEntry) => {
    if (!entry.is_dir) return;
    const sep = hostPath.includes("\\") ? "\\" : "/";
    const newPath = hostPath.endsWith(sep)
      ? `${hostPath}${entry.name}`
      : `${hostPath}${sep}${entry.name}`;
    listHost(newPath);
  };

  const deviceNavUp = () => {
    if (devicePath === "/") return;
    const parent = devicePath.substring(0, devicePath.lastIndexOf("/")) || "/";
    listDevice(parent);
  };

  const deviceNavInto = (entry: FileEntry) => {
    if (!entry.is_dir) return;
    const newPath =
      devicePath === "/" ? `/${entry.name}` : `${devicePath}/${entry.name}`;
    listDevice(newPath);
  };

  const browseHost = async () => {
    try {
      const selected = await open({
        directory: true,
        multiple: false,
        title: "Select a folder",
      });
      if (selected && typeof selected === "string") await listHost(selected);
    } catch (e) {
      console.error("Dialog error:", e);
    }
  };

  const pickAndUpload = async () => {
    try {
      const selected = await open({
        multiple: false,
        title: "Select file to upload",
      });
      if (selected && typeof selected === "string") {
        const fileName = selected.split(/[\\/]/).pop() || "file";
        const remotePath =
          devicePath === "/" ? `/${fileName}` : `${devicePath}/${fileName}`;
        setBusyTransfer(true);
        setStatus(`Uploading ${fileName}…`);
        await invoke("push_file", {
          id: device_id,
          localPath: selected,
          remotePath,
        });
        showStatus(`Uploaded ${fileName}`);
        listDevice(devicePath);
      }
    } catch (e: any) {
      showStatus(`Upload failed: ${e}`);
    } finally {
      setBusyTransfer(false);
    }
  };

  const downloadSelected = async () => {
    if (!selectedDevice) return;
    const entry = deviceEntries.find((e) => e.name === selectedDevice);
    if (!entry || entry.is_dir) {
      showStatus("Select a file to download");
      return;
    }
    try {
      const savePath = await open({
        directory: true,
        multiple: false,
        title: "Select download folder",
      });
      if (!savePath || typeof savePath !== "string") return;
      const remotePath =
        devicePath === "/" ? `/${entry.name}` : `${devicePath}/${entry.name}`;
      const localPath = `${savePath}/${entry.name}`;
      setBusyTransfer(true);
      setStatus(`Downloading ${entry.name}…`);
      await invoke("pull_file", { id: device_id, remotePath, localPath });
      showStatus(`Downloaded to ${localPath}`);
    } catch (e: any) {
      showStatus(`Download failed: ${e}`);
    } finally {
      setBusyTransfer(false);
    }
  };

  const uploadHostFile = async () => {
    if (!selectedHost || !hostPath) return;
    const sep = hostPath.includes("\\") ? "\\" : "/";
    const localPath = hostPath.endsWith(sep)
      ? `${hostPath}${selectedHost}`
      : `${hostPath}${sep}${selectedHost}`;
    const remotePath =
      devicePath === "/" ? `/${selectedHost}` : `${devicePath}/${selectedHost}`;
    try {
      setBusyTransfer(true);
      setStatus(`Uploading ${selectedHost}…`);
      await invoke("push_file", { id: device_id, localPath, remotePath });
      showStatus(`Uploaded ${selectedHost}`);
      listDevice(devicePath);
    } catch (e: any) {
      showStatus(`Upload failed: ${e}`);
    } finally {
      setBusyTransfer(false);
    }
  };

  return (
    <div
      className="file-explorer-overlay"
      onClick={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div className="file-explorer">
        <div className="fe-header">
          <h2>{"File Explorer"}</h2>
          <button className="btn-icon-only" onClick={onClose} title="Close">
            <X />
          </button>
        </div>

        {busyTransfer && (
          <div className="progress-track">
            <div className="progress-fill indeterminate" />
          </div>
        )}
        {status && <div className="fe-status">{status}</div>}

        <div className="fe-panels">
          <div className="fe-panel">
            <div className="fe-panel-header">
              <span>{"Host"}</span>
              <div style={{ display: "flex", gap: 4 }}>
                <button
                  className="btn-secondary btn-sm"
                  onClick={hostNavUp}
                  disabled={!hostPath || hostLoading}
                >
                  <ArrowUp /> Up
                </button>
                <button className="btn-secondary btn-sm" onClick={browseHost}>
                  <FolderOpen /> {"Browse"}
                </button>
              </div>
            </div>
            <div className="fe-path">
              {hostPath || "No folder selected — click Browse"}
            </div>
            <div className="fe-actions">
              <button
                className="btn-primary btn-sm"
                onClick={pickAndUpload}
                disabled={deviceLoading || busyTransfer}
              >
                <Upload /> Upload File
              </button>
              {selectedHost &&
                !hostEntries.find((e) => e.name === selectedHost)?.is_dir && (
                  <button
                    className="btn-secondary btn-sm"
                    disabled={busyTransfer}
                    onClick={uploadHostFile}
                  >
                    <Upload /> Upload Selected
                  </button>
                )}
            </div>
            {hostError && <div className="fe-error">{hostError}</div>}
            {hostLoading ? (
              <div className="fe-loading">{"Loading…"}</div>
            ) : (
              <ul className="fe-list">
                {hostEntries.length === 0 && !hostError && (
                  <li className="fe-hint">
                    {hostPath
                      ? "Empty folder."
                      : 'Select a folder using "Browse" above.'}
                  </li>
                )}
                {hostEntries.map((entry) => (
                  <li
                    key={entry.name}
                    className={`fe-item ${selectedHost === entry.name ? "fe-selected" : ""}`}
                    onClick={() => {
                      setSelectedHost(entry.name);
                      if (entry.is_dir) hostNavInto(entry);
                    }}
                  >
                    {entry.is_dir ? <Folder size={14} /> : <FileText size={14} />}
                    <span className="fe-name">{entry.name}</span>
                    <span className="fe-size">
                      {entry.is_dir ? "" : formatSize(entry.size)}
                    </span>
                  </li>
                ))}
              </ul>
            )}
          </div>

          <div className="fe-panel">
            <div className="fe-panel-header">
              <span>{"Device"}</span>
              <button
                className="btn-secondary btn-sm"
                onClick={deviceNavUp}
                disabled={deviceLoading || devicePath === "/"}
              >
                <ArrowUp /> Up
              </button>
            </div>
            <div className="fe-path">{devicePath}</div>
            <div className="fe-actions">
              <button
                className="btn-primary btn-sm"
                onClick={downloadSelected}
                disabled={!selectedDevice || deviceLoading || busyTransfer}
              >
                <Download /> Download
              </button>
            </div>
            {deviceError && <div className="fe-error">{deviceError}</div>}
            {deviceLoading ? (
              <div className="fe-loading">{"Loading…"}</div>
            ) : (
              <ul className="fe-list">
                {deviceEntries.length === 0 && !deviceError && (
                  <li className="fe-hint">
                    {"Empty directory"}
                  </li>
                )}
                {deviceEntries.map((entry) => (
                  <li
                    key={entry.name}
                    className={`fe-item ${selectedDevice === entry.name ? "fe-selected" : ""}`}
                    onClick={() => {
                      setSelectedDevice(entry.name);
                      if (entry.is_dir) deviceNavInto(entry);
                    }}
                  >
                    {entry.is_dir ? <Folder size={14} /> : <FileText size={14} />}
                    <span className="fe-name">{entry.name}</span>
                    <span className="fe-perms">{entry.permissions}</span>
                    <span className="fe-size">
                      {entry.is_dir ? "" : formatSize(entry.size)}
                    </span>
                  </li>
                ))}
              </ul>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}
