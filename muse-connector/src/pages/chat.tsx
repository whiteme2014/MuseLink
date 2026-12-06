import { useEffect, useRef } from "react";
import { invoke, isTauri } from "@tauri-apps/api/core";
import { useLanguage } from "@/lib/i18n";

// 「聊天」页签：占位区域只负责量尺寸，真正的 muse.ai 页面由 Rust 侧的子 Webview
// 盖在占位区域上（chat_show / chat_hide）。切走页签、弹窗打开或引导显示时隐藏，
// 避免原生 Webview 遮挡审批弹窗；登录状态保存在 Webview 自己的会话里，登录一次即可。
export default function Chat({ suspended }: { suspended: boolean }) {
  const { t } = useLanguage();
  const host = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!isTauri()) return;
    if (suspended) {
      void invoke("chat_hide").catch(() => undefined);
      return;
    }
    const el = host.current;
    if (!el) return;
    let last = "";
    const sync = () => {
      const rect = el.getBoundingClientRect();
      if (rect.width < 64 || rect.height < 64) return;
      const key = `${rect.left}|${rect.top}|${rect.width}|${rect.height}`;
      if (key === last) return;
      last = key;
      void invoke("chat_show", {
        x: rect.left,
        y: rect.top,
        width: rect.width,
        height: rect.height,
      }).catch(() => undefined);
    };
    sync();
    const timer = window.setInterval(sync, 400);
    window.addEventListener("resize", sync);
    return () => {
      window.clearInterval(timer);
      window.removeEventListener("resize", sync);
      void invoke("chat_hide").catch(() => undefined);
    };
  }, [suspended]);

  return (
    <div
      ref={host}
      className="flex w-full items-center justify-center rounded-lg border bg-card px-4 text-center text-sm text-muted-foreground"
      style={{ height: "calc(100dvh - 218px)", minHeight: 300 }}
    >
      {suspended ? t("弹窗关闭后聊天页会继续显示") : t("正在打开 Muse 聊天…")}
    </div>
  );
}
