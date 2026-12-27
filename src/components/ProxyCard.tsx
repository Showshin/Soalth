import { notify } from "../workspace";
import { open } from "@tauri-apps/plugin-dialog";
import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { ShieldCheck } from "lucide-react";

interface Props {
  device_id: string;
  device_status: string;
  rootEnabled?: boolean;
}

type ActionState = "idle" | "loading" | "done";

export default function ProxyCard({
  device_id,
  device_status,
  rootEnabled,
}: Props) {
  const [proxyHost, setProxyHost] = useState("10.0.2.2");
  const [proxyPort, setProxyPort] = useState("8080");
  const [proxyEnabled, setProxyEnabled] = useState(false);
  const [states, setStates] = useState<Record<string, ActionState>>({});

  useEffect(() => {
    let active = true;
    setProxyHost("10.0.2.2");
    setProxyPort("8080");
    setProxyEnabled(false);
    invoke<any>("enable_proxy", { id: device_id })
      .then((p) => {
        if (!active) return;
        if (p) {
          setProxyPort(String(p.port));
          setProxyHost(p.host);
          setProxyEnabled(!!p.enabled);
        }
      })
      .catch(() => {});
    return () => {
      active = false;
    };
  }, [device_id]);

  const mark = (key: string, s: ActionState) => {
    setStates((prev) => ({ ...prev, [key]: s }));
    if (s === "done") setTimeout(() => mark(key, "idle"), 1500);
  };

  const handleProxyToggle = async () => {
    const key = "proxy";
    const enabled = !proxyEnabled;
    const portNum = parseInt(proxyPort, 10) || 8080;
    mark(key, "loading");
    try {
      await invoke("set_device_proxy", {
        id: device_id,
        host: proxyHost.trim() || "10.0.2.2",
        port: portNum,
        enabled,
      });
      setProxyEnabled(enabled);
      mark(key, "done");
      notify(enabled ? `Proxy enabled (${proxyHost}:${portNum})` : "Proxy disabled", "success");
    } catch (e) {
      notify(e, "error");
      mark(key, "idle");
    }
  };

  const handleInstallCert = async () => {
    const key = "cert";
    try {
      const certPath = await open({
        title: "Select Certificate (.crt, .pem)",
        filters: [
          { name: "Certificates", extensions: ["crt", "pem", "cer", "der"] },
        ],
        multiple: false,
      });
      if (!certPath) return;
      mark(key, "loading");
      const result = await invoke<string>("install_cert", {
        id: device_id,
        certPath: certPath as string,
      });
      notify(result, "success");
      mark(key, "done");
    } catch (e) {
      notify(e, "error");
      mark(key, "idle");
    }
  };

  const isRunning = device_status === "running";
  const needsRoot = !rootEnabled || !isRunning;

  return (
    <div className="proxy-card">
      <div className="proxy-card-row">
        <input
          type="text"
          value={proxyHost}
          onChange={(e) => setProxyHost(e.target.value)}
          placeholder="10.0.2.2"
          disabled={proxyEnabled || !isRunning}
          className="proxy-input"
        />
        <span>:</span>
        <input
          type="number"
          value={proxyPort}
          onChange={(e) => setProxyPort(e.target.value)}
          placeholder="8080"
          disabled={proxyEnabled || !isRunning}
          className="proxy-input-port"
        />
        <button
          className={`qa-btn ${proxyEnabled ? "recording" : ""} ${
            states["proxy"] === "loading" ? "loading" : ""
          } ${states["proxy"] === "done" ? "done" : ""}`}
          disabled={!isRunning || states["proxy"] === "loading"}
          onClick={handleProxyToggle}
        >
          {proxyEnabled ? "Disable" : "Enable"}
        </button>
      </div>

      <div className="proxy-card-row">
        <button
          className={`qa-btn ${states["cert"] === "loading" ? "loading" : ""} ${
            states["cert"] === "done" ? "done" : ""
          }`}
          onClick={handleInstallCert}
          disabled={needsRoot || states["cert"] === "loading"}
        >
          <ShieldCheck />
          {"Install CA Cert"}
        </button>
        {!isRunning ? (
          <span className="proxy-hint">
            {"Start device to configure proxy"}
          </span>
        ) : !rootEnabled ? (
          <span className="proxy-hint">
            {"ADB Root required for system CA cert"}
          </span>
        ) : null}
      </div>
    </div>
  );
}
