import { useEffect, useState } from "react";
import { registerServiceWorker } from "./push";
import { unsafeToReload } from "./offline";
import { queue, active } from "./outbox";

export function UpdatePrompt() {
  const [worker, setWorker] = useState<ServiceWorker>();
  const [note, setNote] = useState("");
  useEffect(() => {
    let dispose: (() => void) | undefined;
    let cancelled = false;
    void registerServiceWorker().then(reg => {
      if (!reg || cancelled) return;
      let last = Date.now();
      const show = () => {
        if (reg.waiting && navigator.serviceWorker.controller) setWorker(reg.waiting);
      };
      const watch = () => {
        const installing = reg.installing;
        installing?.addEventListener("statechange", () => {
          if (!cancelled && installing.state === "installed") show();
        });
      };
      const check = () => {
        if (document.hidden || Date.now() - last < 3600000) return;
        last = Date.now();
        void reg.update().catch(() => {});
      };
      reg.addEventListener("updatefound",watch);
      document.addEventListener("visibilitychange",check);
      window.addEventListener("pwa-ready",show);
      watch();
      show();
      dispose = () => {
        reg.removeEventListener("updatefound",watch);
        document.removeEventListener("visibilitychange",check);
        window.removeEventListener("pwa-ready",show);
      };
    });
    return () => { cancelled = true; dispose?.(); };
  }, []);
  if (!worker) return null;
  return <aside className="update-prompt" role="status">
    <span>{note || "新版已下载"}</span>
    <button className="chip accent" onClick={() => {
      if (unsafeToReload() || queue().some(active) || document.querySelector(".composer-upload-head,.preparing")) {
        setNote("有未保存内容或正在发送");
        return;
      }
      navigator.serviceWorker.addEventListener("controllerchange", () => location.reload(), {once:true});
      worker.postMessage({type:"APPLY_UPDATE"});
    }}>更新</button>
    <button className="chip" onClick={() => setWorker(undefined)}>稍后</button>
  </aside>;
}
