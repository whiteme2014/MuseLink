import { useEffect, useRef, useState } from "react";
import { invoke, isTauri } from "@tauri-apps/api/core";
import { useLanguage } from "@/lib/i18n";

// 「聊天」页签：占位区域只负责量尺寸，真正的 muse.ai 页面由 Rust 侧的子 Webview
// 盖在占位区域上（chat_show / chat_hide）。切走页签、弹窗打开或引导显示时隐藏，
// 避免原生 Webview 遮挡审批弹窗；登录状态保存在 Webview 自己的会话里，登录一次即可。
// Rust 侧 chat_show / chat_hide 是 async command 并在 spawn_blocking 里执行，
// 避免 Windows 上同步 command 里 add_child 的已知死锁；这里调用失败时不更新
// 尺寸键，下一轮轮询会自动重试，错误原文会显示在占位区，方便定位失败环节。
export default function Chat({ suspended }: { suspended: boolean }) {
  const { t } = useLanguage();
  const host = useRef<HTMLDivElement>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (!isTauri()) return;
    if (suspended) {
      void invoke("chat_hide").catch((e: unknown) => {
        console.error("chat_hide failed", e);
      });
      return;
    }
    const el = host.current;
    if (!el) return;
    let last = "";
    let inFlight = false;
    const sync = () => {
      if (inFlight) return;
      const rect = el.getBoundingClientRect();
      if (rect.width < 64 || rect.height < 64) return;
      const key = `${rect.left}|${rect.top}|${rect.width}|${rect.height}`;
      if (key === last) return;
      inFlight = true;
      void invoke("chat_show", {
        x: rect.left,
        y: rect.top,
        width: rect.width,
        height: rect.height,
      })
        .then(() => {
          // 只有成功才记下尺寸键；失败时保留旧键，下一轮轮询会自动重试。
          last = key;
          setError(null);
        })
        .catch((e: unknown) => {
          console.error("chat_show failed", e);
          setError(typeof e === "string" ? e : String(e));
        })
        .finally(() => {
          inFlight = false;
        });
    };
    sync();
    const timer = window.setInterval(sync, 400);
    const observer = new ResizeObserver(sync);
    observer.observe(el);
    window.addEventListener("resize", sync);
    return () => {
      window.clearInterval(timer);
      observer.disconnect();
      window.removeEventListener("resize", sync);
      void invoke("chat_hide").catch((e: unknown) => {
        console.error("chat_hide failed", e);
      });
    };
  }, [suspended]);

  return (
    <div
      ref={host}
      className="flex w-full flex-col items-center justify-center gap-2 rounded-lg border bg-card px-4 text-center text-sm text-muted-foreground"
      style={{ height: "calc(100dvh - 218px)", minHeight: 300 }}
    >
      <span>{suspended ? t("弹窗关闭后聊天页会继续显示") : t("正在打开 Muse 聊天…")}</span>
      {!suspended && error ? (
        <span className="max-w-full break-all text-xs text-destructive">{error}</span>
      ) : null}
    </div>
  );
}
