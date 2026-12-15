import React, {
  useState,
  useEffect,
  useRef,
  useLayoutEffect,
  useCallback,
  useMemo,
} from "react";
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import { currentMonitor } from "@tauri-apps/api/window";
import { PhysicalSize, PhysicalPosition } from "@tauri-apps/api/dpi";
import { emit, listen } from "@tauri-apps/api/event";

// ============ 类型 ============

/** OCR识别的一行（已换算为窗口CSS坐标） */
interface OcrLineInfo {
  text: string;
  x: number;
  y: number;
  width: number;
  height: number;
}

/** 渲染块：段落组（一整块）或独立单行（紧凑块） */
interface Block {
  x: number;
  y: number;
  width: number;
  height: number;
  original: string; // 组内原文（\n连接）
  translation: string;
  /** true = 该块本身就是目标语言，不翻译也不铺覆盖块（保留原样） */
  skipOverlay?: boolean;
  /**
   * 原文字号（px）：取自该组 OCR 行高的中位数。
   * 覆盖层默认就用这个字号，保证"与原字体一样大"；
   * 只有在它明显放不下时才按块宽/块高收缩。
   */
  sourceFontPx?: number;
}

interface EngineInfo {
  name: string;
  engine_type: string;
  available: boolean;
  configured: boolean;
}

interface ShotSettings {
  screenshot_components: string[]; // 全序
  screenshot_components_disabled: string[]; // 禁用集合
  overlay_mode: string; // dark=黑底白字 light=白底黑字 none=无背景
  overlay_expand: boolean; // 严格对齐模式：块贴合原文 + 字号饱和填满
  screenshot_freeze_frame: boolean; // 冻结画面：触发瞬间固定屏幕快照
  overlay_default_mode: string; // original=原文 / translated=译文 / last=沿用上次
  overlay_last_mode: string; // "last" 模式下记住的上次选择
}

const DEFAULT_SETTINGS: ShotSettings = {
  screenshot_components: ["engine", "lang", "copy", "close", "settings"],
  screenshot_components_disabled: [],
  screenshot_freeze_frame: true,
  overlay_mode: "dark",
  overlay_expand: false,
  overlay_default_mode: "original",
  overlay_last_mode: "original",
};

/** 按设置解析"本次进入截图时覆盖块该显示原文还是译文" */
function resolveCopyMode(s: {
  overlay_default_mode?: string;
  overlay_last_mode?: string;
}): CopyMode {
  if (s?.overlay_default_mode === "translated") return "translated";
  if (s?.overlay_default_mode === "last") {
    return s?.overlay_last_mode === "translated" ? "translated" : "original";
  }
  return "original";
}

type Phase = "idle" | "select" | "processing" | "result";
type CopyMode = "original" | "translated";


// 菜单语言对：国际通用语 + 亚洲高频语（百度/有道共同支持）
const LANGUAGES = [
  { code: "auto", name: "自动检测" },
  { code: "zh", name: "中文" },
  { code: "en", name: "英语" },
  { code: "ja", name: "日语" },
  { code: "ko", name: "韩语" },
  { code: "ru", name: "俄语" },
  { code: "fr", name: "法语" },
  { code: "de", name: "德语" },
  { code: "es", name: "西班牙语" },
  { code: "pt", name: "葡萄牙语" },
];

// ============ 工具函数 ============

/**
 * 行分组判定：
 * - 行间距 < 中位行高 且 水平方向有重叠 → 同组（一段长文本换行）
 * - 行间距 ≥ 中位行高 → 分组（独立单行）
 * - 同行（y重叠）但水平完全不相交 → 强制分组（后端拆出的左右并排文本，
 *   如表格两列/标签+值；否则垂直间距为负会被误合并）
 * 已知局限：多栏多行交错布局暂不做栏聚类
 */
function groupLines(lines: OcrLineInfo[]): OcrLineInfo[][] {
  const sorted = [...lines].sort((a, b) => a.y - b.y);
  if (sorted.length <= 1) return sorted.length ? [sorted] : [];

  const heights = sorted.map((l) => l.height).sort((a, b) => a - b);
  const medianH = heights[Math.floor(heights.length / 2)] || 1;

  const groups: OcrLineInfo[][] = [[sorted[0]]];
  for (let i = 1; i < sorted.length; i++) {
    const prev = sorted[i - 1];
    const cur = sorted[i];
    const vGap = cur.y - (prev.y + prev.height);
    const xOverlap =
      Math.min(prev.x + prev.width, cur.x + cur.width) - Math.max(prev.x, cur.x);
    if (vGap < medianH && xOverlap > 0) {
      groups[groups.length - 1].push(cur);
    } else {
      groups.push([cur]);
    }
  }
  return groups;
}

/** 多行组的并集矩形 */
function unionRect(lines: OcrLineInfo[]) {
  let minX = Infinity;
  let minY = Infinity;
  let maxX = -Infinity;
  let maxY = -Infinity;
  for (const l of lines) {
    minX = Math.min(minX, l.x);
    minY = Math.min(minY, l.y);
    maxX = Math.max(maxX, l.x + l.width);
    maxY = Math.max(maxY, l.y + l.height);
  }
  return { x: minX, y: minY, width: maxX - minX, height: maxY - minY };
}

/** 字号测量canvas（模块级复用实例） */
let measureCanvas: HTMLCanvasElement | null = null;

/**
 * 计算文本能完整放入色块的最大字号：
 * 用canvas measureText真实测量字符宽度（中英文/换行位置全部精确），
 * 模拟按块宽换行，二分查找总高度≤块高的最大字号——固定系数估算对
 * 中英混排和小色块必然失准，此法从根源上消除文字溢出。
 */
function fitFontSize(
  text: string,
  blockW: number,
  blockH: number,
  /** 严格对齐模式：字号饱和填满（行距上限放宽到 2.0，不留余量） */
  saturated = false,
  /**
   * 原文字号（px）。传了就**优先用它**，只有它在块内放不下时才逐步收缩。
   * 这是"覆盖层字体与原文一致"的关键：不再从"块能塞多大"反推字号。
   */
  preferredSize?: number
): { size: number; lineHeight: number } {
  const fallback = { size: 14, lineHeight: 1.3 };
  const t = (text || "").trim();
  if (!t || blockW <= 14 || blockH <= 10) return fallback;

  if (!measureCanvas) measureCanvas = document.createElement("canvas");
  const ctx = measureCanvas.getContext("2d");
  if (!ctx) return fallback;

  const family = `"Segoe UI", "Microsoft YaHei", sans-serif`;
  const usableW = Math.max(4, blockW - 12); // 减去左右padding
  const usableH = Math.max(4, blockH - 8); // 减去上下padding
  const paras = t.split("\n");
  let lh = 1.3; // 基准行距（fitFontSize 按块尺寸自适应 1.12~1.45）

  /** 模拟按宽度逐字符换行后的总行数 */
  const wrappedLineCount = (fs: number): number => {
    ctx.font = `${fs}px ${family}`;
    let total = 0;
    for (const raw of paras) {
      if (!raw) {
        total += 1;
        continue;
      }
      let cur = "";
      let n = 1;
      for (const ch of raw) {
        const test = cur + ch;
        if (cur && ctx.measureText(test).width > usableW) {
          n += 1;
          cur = ch;
        } else {
          cur = test;
        }
      }
      total += n;
    }
    return total;
  };

  /** 固定行距下的最大可容纳字号 */
  const bestSize = (lineH: number): number => {
    let lo = 10; // 字号下限：过小不可读（用户反馈：下限再大一点）
    let hi = 48;
    let best = 10;
    while (lo <= hi) {
      const mid = Math.floor((lo + hi) / 2);
      if (wrappedLineCount(mid) * mid * lineH <= usableH) {
        best = mid;
        lo = mid + 1;
      } else {
        hi = mid - 1;
      }
    }
    return best;
  };

  // ===== 规格优先级：原文字号 > 塞满块 =====
  // 用户要求"覆盖层字体大小必须与原字体一样、准确无误"。
  // 所以先用 OCR 行高推出的原文字号；只有它确实放不下才逐步收缩。
  // 注意：译文（中文）通常比原文（英文）短，同字号下更容易放下，
  // 所以绝大多数情况会**原样保留原文字号**。
  let size: number;
  if (preferredSize && preferredSize >= 8) {
    // 原文字号，四舍五入到整数（避免 13.6px 这类值导致行高抖动）
    let cand = Math.round(preferredSize);
    // 最多下探到原文的 60%：再小就明显小于原文，不如让块略微溢出
    const floor = Math.max(8, Math.round(preferredSize * 0.6));
    size = cand;
    // 放不下就逐级收缩，但**不低于 floor**
    let guard = 0;
    while (size > floor && guard < 40 && wrappedLineCount(size) * size * lh > usableH) {
      size -= 1;
      guard += 1;
    }
    // 行距跟随原文字号的观感（单行块用紧凑行距，多行略放宽）
    lh = wrappedLineCount(size) > 1 ? 1.25 : 1.2;
  } else {
    size = bestSize(lh);
    // 标准行距放不下（字号贴下限）：压行距换更大字号（严格对齐的小色块受益）
    if (size <= 12) {
      const compact = bestSize(1.12);
      if (compact > size) {
        size = compact;
        lh = 1.12;
      }
    }
  }
  // 行距处理：
  // - **原文字号模式**（preferredSize 生效）：行距固定贴近原文观感，
  //   不再"上浮铺满"——否则字距被拉开，看起来就和原文不一样了。
  // - 否则（无原文字号可用）：沿用旧的"铺满色块"逻辑，
  //   严格对齐模式上限 2.0，普通模式 1.45。
  const lines = wrappedLineCount(size);
  if (preferredSize && preferredSize >= 8) {
    // 保持上面按行数定的 1.2 / 1.25，不铺满
  } else if (lines > 1 && lines * size * lh < usableH) {
    lh = Math.min(saturated ? 2.0 : 1.45, usableH / lines / size);
  }
  return { size, lineHeight: lh };
}

/** 覆盖块当前应显示的内容：与菜单栏「原/译」开关同步（原=原文，译=译文） */
function shownBlockText(b: Block, copyMode: CopyMode): string {
  const t = copyMode === "original" ? b.original : b.translation;
  return t && t.trim() ? t : "…";
}

// ============ 组件 ============

const ScreenshotWindow: React.FC = () => {
  // useMemo 稳定窗口对象：getCurrentWebviewWindow() 每次调用返回新实例，
  // 若直接放渲染体/依赖数组，任何 setState 都会让依赖 [win] 的 effect 无限重跑
  // （曾引发截图窗口反复 show/hide 的全系统焦点闪烁风暴）
  const win = useMemo(() => getCurrentWebviewWindow(), []);

  // 启动待命态：窗口常驻但完全透明（触发截图后才进入 select 显示暗幕）
  const [phase, setPhase] = useState<Phase>("idle");
  // 处理阶段反馈：当前子阶段 + 已耗时（秒）
  const [procStage, setProcStage] = useState<"ocr" | "translate">("ocr");
  const [procSeconds, setProcSeconds] = useState(0);
  const [dragging, setDragging] = useState(false);
  const [selection, setSelection] = useState({ x: 0, y: 0, width: 0, height: 0 });
  const [blocks, setBlocks] = useState<Block[]>([]);
  // 覆盖块 DOM 引用：渲染后按真实排版收敛字号（见下方 useLayoutEffect）
  const blockEls = useRef<(HTMLDivElement | null)[]>([]);
  const [overlayVisible, setOverlayVisible] = useState(true);
  const [noText, setNoText] = useState(false);
  const [error, setError] = useState("");
  const [retranslating, setRetranslating] = useState(false);
  // 离线翻译模型下载/加载进度（offline-mt-status 事件推送）
  const [mtStatus, setMtStatus] = useState("");
  const [copyMode, setCopyMode] = useState<CopyMode>("original");

  const [engines, setEngines] = useState<EngineInfo[]>([]);
  const [engineIdx, setEngineIdx] = useState(0);
  const [engineMenuOpen, setEngineMenuOpen] = useState(false);
  const [settings, setSettings] = useState<ShotSettings>(DEFAULT_SETTINGS);
  // 冻结画面：触发瞬间后端预截的全屏快照 dataURL（实时模式/截屏失败为 null 不渲染）
  const [snapshotUrl, setSnapshotUrl] = useState<string | null>(null);

  // Ctrl+拖动 / Ctrl+双击累积的文字片段（多段，复制时按操作顺序合并）；
  // whole=双击整段拾取（可再次Ctrl+双击取消）；range=拾取时的选区快照，
  // 供 Custom Highlight API 多范围同时高亮（观感与原生选区一致）
  const [picked, setPicked] = useState<
    { text: string; block: number | null; whole: boolean; range: Range }[]
  >([]);
  const [ctrlHeld, setCtrlHeld] = useState(false);
  // 译文语言（菜单可选，持久化到 settings.default_translation_direction）；
  // 原文语言不再由用户指定，固定 auto 交给引擎自动检测
  const [, setSrcLang] = useState("auto");
  const [dstLang, setDstLang] = useState("zh");
  const [langMenu, setLangMenu] = useState<null | "src" | "dst">(null);
  // 本次按下的拖拽是否带Ctrl（mousedown时快照，避免先松Ctrl再松鼠标导致误清空）
  const dragWasCtrl = useRef(false);
  // 截图流水线代号：退出/重新触发时自增，使进行中的异步流程作废（防止ESC后窗口弹回）
  const runIdRef = useRef(0);

  // 按键组（菜单组）
  const [groupPos, setGroupPos] = useState({ x: -9999, y: -9999 });
  const [groupDragging, setGroupDragging] = useState(false);
  const groupDragged = useRef(false);
  const dragOffset = useRef({ x: 0, y: 0 });
  const groupRef = useRef<HTMLDivElement>(null);

  const startPoint = useRef({ x: 0, y: 0 });
  const scaleFactor = useRef(1);
  const monitorPos = useRef({ x: 0, y: 0 });

  // 启动：全屏化窗口 + 加载设置与引擎
  useEffect(() => {
    (async () => {
      try {
        const monitor = await currentMonitor();
        if (monitor) {
          scaleFactor.current = monitor.scaleFactor || 1;
          monitorPos.current = { x: monitor.position.x, y: monitor.position.y };
          await win.setSize(
            new PhysicalSize(monitor.size.width, monitor.size.height)
          );
          await win.setPosition(
            new PhysicalPosition(monitor.position.x, monitor.position.y)
          );
        }
      } catch (e) {
        console.error("初始化截图窗口失败:", e);
      }

      try {
        const [s, es] = await Promise.all([
          invoke<any>("get_app_settings"),
          invoke<EngineInfo[]>("list_engines"),
        ]);
        setSettings({
          screenshot_components:
            s?.screenshot_components ?? DEFAULT_SETTINGS.screenshot_components,
          screenshot_components_disabled:
            s?.screenshot_components_disabled ?? [],
          overlay_mode: s?.overlay_mode || DEFAULT_SETTINGS.overlay_mode,
          overlay_expand: !!s?.overlay_expand,
          screenshot_freeze_frame: s?.screenshot_freeze_frame ?? true,
          overlay_default_mode: String(s?.overlay_default_mode || "original"),
          overlay_last_mode: String(s?.overlay_last_mode || "original"),
        });
        const dir = String(s?.default_translation_direction || "auto->zh").split("->");
        setSrcLang(dir[0] || "auto");
        setDstLang(dir[1] || "zh");
        // 双向绑定：初始选中引擎来自设置的"当前翻译源"
        const configured = (es as EngineInfo[]).filter((e) => e.configured);
        setEngines(configured);
        const preferred = String(s?.current_engine || "");
        const pi = configured.findIndex((e) => e.name === preferred);
        setEngineIdx(pi >= 0 ? pi : 0);
      } catch {}
    })();
    // 依赖 []：启动初始化只跑一次（win 已 useMemo 稳定；此前依赖 [win] +
    // effect 内 setState 曾构成无限循环，驱动窗口 show/hide 风暴）
  }, []);

  // 设置保存后实时生效
  useEffect(() => {
    const un = listen("screenshot-settings-updated", async () => {
      try {
        const s = await invoke<any>("get_app_settings");
        setSettings({
          screenshot_components:
            s?.screenshot_components ?? DEFAULT_SETTINGS.screenshot_components,
          screenshot_components_disabled:
            s?.screenshot_components_disabled ?? [],
          overlay_mode: s?.overlay_mode || DEFAULT_SETTINGS.overlay_mode,
          overlay_expand: !!s?.overlay_expand,
          screenshot_freeze_frame: s?.screenshot_freeze_frame ?? true,
          overlay_default_mode: String(s?.overlay_default_mode || "original"),
          overlay_last_mode: String(s?.overlay_last_mode || "original"),
        });
        const dir = String(s?.default_translation_direction || "auto->zh").split("->");
        setSrcLang(dir[0] || "auto");
        setDstLang(dir[1] || "zh");
      } catch {}
      try {
        const es = await invoke<EngineInfo[]>("list_engines");
        const configured = es.filter((e) => e.configured);
        setEngines(configured);
        const s = await invoke<any>("get_app_settings");
        // 双向绑定：设置中的"当前翻译源"同步到菜单选中项
        const preferred = String(s?.current_engine || "");
        setEngineIdx((i) => {
          const pi = configured.findIndex((e) => e.name === preferred);
          return pi >= 0 ? pi : configured.length ? Math.min(i, configured.length - 1) : 0;
        });
      } catch {}
    });
    return () => {
      un.then((f) => f());
    };
  }, []);

  // 从设置页返回截图窗口时恢复置顶
  useEffect(() => {
    const un = win.onFocusChanged(({ payload: focused }) => {
      if (focused) {
        win.setAlwaysOnTop(true).catch(() => {});
      }
    });
    return () => {
      un.then((f) => f());
    };
  }, [win]);

  // Ctrl按住状态（多选拖选模式）
  useEffect(() => {
    const down = (e: KeyboardEvent) => {
      if (e.key === "Control") setCtrlHeld(true);
    };
    const up = (e: KeyboardEvent) => {
      if (e.key === "Control") setCtrlHeld(false);
    };
    const blur = () => setCtrlHeld(false);
    window.addEventListener("keydown", down);
    window.addEventListener("keyup", up);
    window.addEventListener("blur", blur);
    return () => {
      window.removeEventListener("keydown", down);
      window.removeEventListener("keyup", up);
      window.removeEventListener("blur", blur);
    };
  }, []);

  // 多片段同时高亮：Custom Highlight API 可同时绘制多个选区范围，
  // 观感与原生选中一致（无Ctrl时原生选区只有一个，无法同时显示多段）
  useEffect(() => {
    const css = window.CSS as any;
    if (!css?.highlights) return;
    if (picked.length === 0) {
      css.highlights.delete("picked");
      return;
    }
    const ranges = picked.map((p) => p.range).filter(Boolean);
    try {
      const HighlightCtor = (window as any).Highlight;
      if (HighlightCtor && ranges.length > 0) {
        css.highlights.set("picked", new HighlightCtor(...ranges));
      }
    } catch {}
    return () => {
      css.highlights.delete("picked");
    };
  }, [picked]);

  // 处理中计时器：每秒刷新耗时显示
  useEffect(() => {
    if (phase !== "processing") return;
    setProcSeconds(0);
    const t = setInterval(() => setProcSeconds((s) => s + 1), 1000);
    return () => clearInterval(t);
  }, [phase]);

  /** 移出屏幕待命：替代 hide——全屏置顶窗口的显隐会强制桌面整体重绘（桌面图标闪烁），
   *  移动窗口由 DWM 平滑处理、不波及桌面。穿透恢复失败也有"屏幕外不可点击"兜底 */
  const moveOffScreen = useCallback(async () => {
    try {
      await win.setIgnoreCursorEvents(true);
    } catch {}
    try {
      await win.setPosition(new PhysicalPosition(-32000, -32000));
    } catch {}
  }, [win]);

  /** 回归屏幕并取焦点（框选/截图/结果阶段窗口必须可见可交互） */
  const moveOnScreen = useCallback(async () => {
    try {
      await win.setPosition(
        new PhysicalPosition(monitorPos.current.x, monitorPos.current.y)
      );
      await win.setFocus();
    } catch {}
  }, [win]);

  /** 重置到框选模式（退出/重新触发共用） */
  const resetState = useCallback(() => {
    runIdRef.current += 1; // 作废进行中的截图流水线
    setPhase("select");
    setDragging(false);
    setBlocks([]);
    setOverlayVisible(true);
    setNoText(false);
    setError("");
    setMtStatus("");
    // 覆盖层默认显示：原文 / 译文 / 上次（截图菜单里的最后一次选择）
    setCopyMode(resolveCopyMode(settings));
    setPicked([]);
    setGroupDragging(false);
    setEngineMenuOpen(false);
    setLangMenu(null);
    groupDragged.current = false;
    setSelection({ x: 0, y: 0, width: 0, height: 0 });
    // 冻结画面：取触发瞬间后端预截的全屏快照（实时模式/截屏失败返回 null 不渲染）。
    // 后端返回 Result<Option<String>> → IPC 序列化为裸字符串或 null（非对象）
    void invoke<string | null>("take_snapshot")
      .then((img) => setSnapshotUrl(img ?? null))
      .catch(() => setSnapshotUrl(null));
    // 触发时窗口可能停在屏幕外待命位：回归屏幕（Rust 侧已 show + 置前台）
    void moveOnScreen();
  }, [moveOnScreen, settings]);

  // 托盘菜单/全局快捷键触发截图：Rust侧已显示窗口，这里重置到框选模式
  useEffect(() => {
    const un = listen("trigger-screenshot", () => resetState());
    return () => {
      un.then((f) => f());
    };
  }, [resetState]);

  // 离线翻译模型下载/加载进度推送
  useEffect(() => {
    const u3 = listen<string>("offline-mt-status", (e) => setMtStatus(e.payload));
    return () => {
      u3.then((f) => f());
    };
  }, []);

  /** 退出截图翻译：移出屏幕待命（屏幕外不可点击不可见——穿透恢复失败也有兜底） */
  const exit = useCallback(async () => {
    runIdRef.current += 1;
    setPhase("idle");
    setDragging(false);
    setSelection({ x: 0, y: 0, width: 0, height: 0 });
    setSnapshotUrl(null);
    await moveOffScreen();
  }, [moveOffScreen]);

  // ESC 兜底双保险：
  // 1) 后端监视线程检测 ESC 物理键（与焦点/NOACTIVATE 无关）后推送 exit-screenshot
  // 2) 前端 150ms 轮询 poll_esc
  // idle 态两者都不工作，不影响系统其他场合的 ESC
  useEffect(() => {
    const un = listen("exit-screenshot", () => exit());
    return () => {
      un.then((f) => f());
    };
  }, [exit]);

  useEffect(() => {
    if (phase === "idle") return;
    const t = setInterval(async () => {
      try {
        if (await invoke<boolean>("poll_esc")) exit();
      } catch {}
    }, 150);
    return () => clearInterval(t);
  }, [phase, exit]);

  // ESC退出
  useEffect(() => {
    const h = (e: KeyboardEvent) => {
      if (e.key === "Escape") exit();
    };
    window.addEventListener("keydown", h);
    return () => window.removeEventListener("keydown", h);
  }, [exit]);

  // ============ 选择与处理 ============

  const handleRootMouseDown = (e: React.MouseEvent) => {
    if (e.button !== 0) return; // 仅左键
    // 双击防闪：抑制原生"双击选词"高亮（双击逻辑在onDoubleClick中处理）
    if (e.detail >= 2) e.preventDefault();
    if (phase === "select") {
      setDragging(true);
      setError("");
      startPoint.current = { x: e.clientX, y: e.clientY };
      setSelection({ x: e.clientX, y: e.clientY, width: 0, height: 0 });
    } else if (phase === "result") {
      // 快照本次按下的修饰键（mouseup阶段使用）
      dragWasCtrl.current = ctrlHeld;
      // Ctrl多选拖选模式：不切换覆盖层，允许原生拖选开始
      if (ctrlHeld) return;
      // 引擎/语言菜单打开时：点击菜单外仅关闭菜单，不切换覆盖层
      if (engineMenuOpen) {
        setEngineMenuOpen(false);
        return;
      }
      if (langMenu) {
        setLangMenu(null);
        return;
      }
      // 左键点击块外：隐藏/显示翻译结果
      setOverlayVisible((v) => !v);
    }
  };

  const handleRootMouseMove = (e: React.MouseEvent) => {
    if (!dragging) return;
    const s = startPoint.current;
    setSelection({
      x: Math.min(s.x, e.clientX),
      y: Math.min(s.y, e.clientY),
      width: Math.abs(e.clientX - s.x),
      height: Math.abs(e.clientY - s.y),
    });
  };

  const handleRootMouseUp = async () => {
    // 结果阶段：Ctrl+拖动累积片段 / 普通拖动覆盖式单选
    if (phase === "result") {
      const nativeSel = window.getSelection();
      const sel = nativeSel?.toString().trim() ?? "";
      if (dragWasCtrl.current) {
        if (sel && nativeSel && nativeSel.rangeCount > 0) {
          setPicked((prev) => [
            ...prev,
            {
              text: sel,
              block: null,
              whole: false,
              range: nativeSel.getRangeAt(0).cloneRange(),
            },
          ]);
        }
        // 原生选区保留可见；累积片段由 Custom Highlight 多范围持续高亮
      } else if (sel) {
        // 普通拖动=覆盖式单选，清空之前累积
        setPicked([]);
      }
      return;
    }
    if (!dragging) return;
    setDragging(false);
    if (selection.width < 8 || selection.height < 8) {
      setSelection({ x: 0, y: 0, width: 0, height: 0 });
      return;
    }
    await processSelection(selection);
  };

  /** 截图 → OCR → 分组判定 → 逐组翻译 → 显示结果 */
  const processSelection = async (sel: {
    x: number;
    y: number;
    width: number;
    height: number;
  }) => {
    const runId = ++runIdRef.current;
    /** 每次await后校验：期间若退出/重新触发则静默放弃本次流程 */
    const stale = () => runIdRef.current !== runId;
    setPhase("processing");
    setProcStage("ocr");
    setProcSeconds(0);
    setPicked([]);
    const sf = scaleFactor.current || 1;
    const physX = Math.round(monitorPos.current.x + sel.x * sf);
    const physY = Math.round(monitorPos.current.y + sel.y * sf);
    const physW = Math.round(sel.width * sf);
    const physH = Math.round(sel.height * sf);

    try {
      // 冻结画面：窗口全程不动，直接从触发瞬间的快照裁剪选区（动态内容所见即所得）；
      // 实时画面：移出屏幕后现场截选区（旧行为，等移动生效需 150ms）
      if (settings.screenshot_freeze_frame) {
        await invoke("crop_snapshot_region", {
          x: physX,
          y: physY,
          width: physW,
          height: physH,
        });
        if (stale()) return;
        // 冻结画面撤掉（去翻译一闪而过），此后显示真实屏幕 + 处理面板
        setSnapshotUrl(null);
      } else {
        // 移出屏幕（而非 hide），避免截到自身且不触发桌面重绘
        await moveOffScreen();
        await new Promise((r) => setTimeout(r, 150));
        if (stale()) return;

        // 纯截图（后端暂存像素；冻结快照不可用时后端也兜底现场截）
        await invoke("crop_snapshot_region", {
          x: physX,
          y: physY,
          width: physW,
          height: physH,
        });
        if (stale()) return;

        // 立即回归屏幕：选区边框+加载面板在OCR/翻译期间全程可见
        // （OCR与翻译才是耗时大头，此前窗口全程隐藏导致纯空白等待）
        await moveOnScreen();
      }

      // OCR（较慢，但面板已可见）
      const ocr = await invoke<{
        lines: OcrLineInfo[];
        language: string;
      }>("ocr_stored_capture");
      if (stale()) return;

      // 物理像素（相对截图区域）→ 窗口CSS坐标
      const cssLines: OcrLineInfo[] = ocr.lines.map((l) => ({
        text: l.text,
        x: sel.x + l.x / sf,
        y: sel.y + l.y / sf,
        width: l.width / sf,
        height: l.height / sf,
      }));

      if (cssLines.length === 0) {
        setNoText(true);
        setBlocks([]);
        setPhase("result");
        await moveOnScreen();
        return;
      }

      // 分组判定
      const groups = groupLines(cssLines);
      const groupTexts = groups.map((g) => g.map((l) => l.text).join("\n"));

      // 渲染块：单组=用户框选框整块；多组=各组并集矩形（独立单行为紧凑块）
      const newBlocks: Block[] = groups.map((g, gi) => {
        // 原文字号 = 该组 OCR 行高的中位数（行高即文字实际占高，最接近原字号）
        const hs = g.map((l) => l.height).sort((a, b) => a - b);
        const sourceFontPx = hs.length ? hs[Math.floor(hs.length / 2)] : undefined;
        if (groups.length === 1) {
          return {
            x: sel.x,
            y: sel.y,
            width: sel.width,
            height: sel.height,
            original: groupTexts[0],
            translation: "",
            sourceFontPx,
          };
        }
        const r = unionRect(g);
        return { ...r, original: groupTexts[gi], translation: "", sourceFontPx };
      });
      setBlocks(newBlocks);

      // 诊断（仅在 ST_DEBUG_BLOCKS=1 时后端才落盘）：记录选区/OCR行/分组/块几何，
      // 用于定位覆盖块与原文行不对齐的问题；fire-and-forget，不阻塞翻译流程
      void invoke("dump_ocr_debug", {
        payload: JSON.stringify({
          scaleFactor: sf,
          selection: sel,
          ocrLines: cssLines,
          groupCount: groups.length,
          groups: groups.map((g) => g.map((l) => l.text)),
          blocks: newBlocks.map((b) => ({
            x: b.x,
            y: b.y,
            w: b.width,
            h: b.height,
            original: b.original,
          })),
        }),
      }).catch(() => {});

      // 窗口已恢复可见（截图完成后），只需切换到翻译阶段文案
      setProcStage("translate");

      // 逐**行**翻译（不是逐组）。
      // 关键原因：整组文本里只要混有中文，百度会把整段判成"中文"并原样返回，
      // 导致英文部分完全不翻译（实测 4 组里有 2 组整组没翻）。
      // 拆成单行后每行独立判定语种，英文行才会被正确翻成中文。
      const engineName = engines[engineIdx]?.name;
      const flatLines: string[] = [];
      const groupSpans: Array<{ start: number; count: number }> = [];
      for (const g of groupTexts) {
        const parts = g.split("\n");
        groupSpans.push({ start: flatLines.length, count: parts.length });
        flatLines.push(...parts);
      }
      const flatRes = await invoke<{
        translations: string[];
        engine_used: string;
        skipped?: boolean[];
        all_already_target?: boolean;
      }>("translate_lines", {
        lines: flatLines,
        from: "auto", // 原文语言一律自动检测
        to: dstLang,
        engine: engineName ?? null,
      });
      // 按原分组把译文拼回
      const res = {
        translations: groupSpans.map((sp) =>
          flatRes.translations.slice(sp.start, sp.start + sp.count).join("\n")
        ),
        engine_used: flatRes.engine_used,
        skipped: groupSpans.map((sp) =>
          flatRes.skipped?.slice(sp.start, sp.start + sp.count).every(Boolean) ?? false
        ),
        all_already_target: flatRes.all_already_target,
      };
      if (stale()) return;

      // 诊断开关：localStorage.ST_TRACE='1' 时输出翻译结果，便于排查显示问题
      if (localStorage.getItem("ST_TRACE") === "1") {
        console.log("[ST-TRACE] dstLang=", dstLang, "copyMode=", copyMode);
        console.log("[ST-TRACE] flatLines=", flatLines);
        console.log("[ST-TRACE] translations=", flatRes.translations);
        console.log("[ST-TRACE] skipped=", flatRes.skipped);
      }

      // skipped = 该块本来就是目标语言：不翻译、也不铺覆盖块（保留原样）
      setBlocks(
        newBlocks.map((b, i) => ({
          ...b,
          translation: res.translations[i] ?? "",
          skipOverlay: !!res.skipped?.[i],
        }))
      );
      setNoText(false);
      setOverlayVisible(true);
      groupDragged.current = false;
      setPhase("result");
      // 整批文本本来就都是译文语言（例如框选中文、目标也是中文）：
      // 这是**正常结果**，不是错误——静默保持原文即可。
      // （此前误用 setError，小选区会被渲染成红色感叹号，让用户以为出错了）
      await moveOnScreen();
    } catch (e: any) {
      if (stale()) return; // 已退出：不再弹窗显示过期报错
      // 报错信息显示在框选区域内（红字居中），菜单栏保持可用（可切换引擎重试）
      setError(typeof e === "string" ? e : "截图处理失败");
      setBlocks([]);
      setNoText(false);
      setPhase("result");
      try {
        await moveOnScreen();
      } catch {}
    }
  };

  // ============ 按键组（菜单组） ============

  // 位置：底边居中下方对齐；超出屏幕下方 → 底边居中上方对齐（仍锚定底边）
  useLayoutEffect(() => {
    if (phase !== "result" || groupDragged.current) return;
    const el = groupRef.current;
    if (!el) return;
    const r = el.getBoundingClientRect();
    const w = r.width || 220;
    const h = r.height || 40;
    const centerX = selection.x + selection.width / 2;
    const bottom = selection.y + selection.height;
    let y = bottom + 10;
    if (y + h > window.innerHeight) {
      y = bottom - 10 - h;
    }
    let x = centerX - w / 2;
    if (x < 8) x = 8;
    if (x + w > window.innerWidth - 8) x = window.innerWidth - 8 - w;
    setGroupPos({ x, y });
  }, [phase, selection]);

  const handleGroupMouseDown = (e: React.MouseEvent) => {
    e.stopPropagation();
    setGroupDragging(true);
    groupDragged.current = true;
    dragOffset.current = { x: e.clientX - groupPos.x, y: e.clientY - groupPos.y };
  };

  useEffect(() => {
    if (!groupDragging) return;
    const onMove = (e: MouseEvent) => {
      setGroupPos({
        x: e.clientX - dragOffset.current.x,
        y: e.clientY - dragOffset.current.y,
      });
    };
    const onUp = () => setGroupDragging(false);
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
    return () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
    };
  }, [groupDragging]);

  /** 用指定引擎重译并刷新覆盖层 */
  const retranslate = async (engineName: string | null, from: string, to: string) => {
    if (blocks.length === 0 || retranslating) return;
    setRetranslating(true);
    try {
      const res = await invoke<{
        translations: string[];
        engine_used: string;
      }>("translate_lines", {
        lines: blocks.map((b) => b.original),
        from,
        to,
        engine: engineName,
      });
      setBlocks((prev) =>
        prev.map((b, i) => ({
          ...b,
          translation: res.translations[i] ?? b.translation,
        }))
      );
    } catch (e: any) {
      setError(typeof e === "string" ? e : "重新翻译失败");
    } finally {
      setRetranslating(false);
    }
  };

  /** 点选菜单中的引擎：关闭菜单；报错状态下=用新引擎重试截图翻译 */
  const selectEngine = async (idx: number) => {
    setEngineMenuOpen(false);
    setEngineIdx(idx);
    // 双向绑定：当前翻译源回写设置
    void (async () => {
      try {
        const s = await invoke<any>("get_app_settings");
        s.current_engine = engines[idx]?.name ?? "";
        await invoke("save_app_settings", { settings: s });
      } catch {}
    })();
    if (error && selection.width > 0) {
      // 报错重试：重新走 截图→OCR→翻译 全链路（框选区域未变）
      setError("");
      await processSelection(selection);
      return;
    }
    await retranslate(engines[idx]?.name ?? null, "auto", dstLang);
  };

  /** 点击引擎按钮：展开引擎菜单 */
  const toggleEngineMenu = () => {
    setLangMenu(null);
    if (engineMenuOpen) {
      setEngineMenuOpen(false);
      return;
    }
    void (async () => {
      try {
        const es = await invoke<EngineInfo[]>("list_engines");
        const configured = es.filter((e) => e.configured);
        setEngines(configured);
        setEngineIdx((i) =>
          configured.length ? Math.min(i, configured.length - 1) : 0
        );
      } catch {}
      setEngineMenuOpen(true);
    })();
  };

  /** 点击原/译语言按钮：展开对应语言菜单 */
  const toggleLangMenu = (which: "src" | "dst") => {
    setEngineMenuOpen(false);
    setLangMenu((v) => (v === which ? null : which));
  };

  /** 应用语言对：持久化设置；结果阶段自动以新语言对重译（译文不能是自动检测） */
  /** 只设置译文语言：原文语言一律自动检测，不再由用户指定 */
  const applyLang = (nextDst: string) => {
    setDstLang(nextDst);
    setSrcLang("auto");
    void (async () => {
      try {
        const s = await invoke<any>("get_app_settings");
        s.default_translation_direction = `auto->${nextDst}`;
        await invoke("save_app_settings", { settings: s });
      } catch {}
    })();
    if (blocks.length > 0 && !error) {
      void retranslate(engines[engineIdx]?.name ?? null, "auto", nextDst);
    }
  };

  const langName = (code: string) =>
    code === "auto"
      ? "自动⇄"
      : LANGUAGES.find((l) => l.code === code)?.name || code;

  const handleLangSelect = (which: "src" | "dst", code: string) => {
    if (which !== "dst") return; // 原文语言不可选
    applyLang(code);
  };

  // 渲染后用真实 DOM 校正字号（用户反馈"文字未完全显示"）：
  // fitFontSize 的 canvas 估算与实际排版存在偏差（中英混排换行点、字体回退、
  // 行高取整），估算偏大时 .block 的 overflow:hidden 会把最后一行裁掉。
  // 这里以实测为准收敛：① 逐像素缩小字号直到装得下；② 缩到下限仍装不下，
  // 就放开固定高度让色块向下生长——宁可多盖一点也不丢字。
  useLayoutEffect(() => {
    if (phase !== "result" || !overlayVisible) return;
    const MIN_FONT = 8;
    blocks.forEach((b, i) => {
      const el = blockEls.current[i];
      if (!el) return;
      const rect = expandedRect(i, b);
      // 每次校正都回到"设计值"再收敛，避免把上一轮的缩小结果当成起点。
      // 用"当前显示内容"（原/译）算，切换开关后字号要跟着重算
      const fit = fitFontSize(
        shownBlockText(b, copyMode),
        rect.width,
        rect.height,
        settings.overlay_expand,
        b.sourceFontPx
      );
      el.style.lineHeight = String(fit.lineHeight);
      // 量真实内容高度：临时切到"自动高度 + 顶部对齐"再量。
      // （align-items:center 时溢出同时发生在上下两侧，scrollHeight 测不到顶部溢出）
      const measure = (): number => {
        const h = el.style.height;
        const a = el.style.alignItems;
        el.style.height = "auto";
        el.style.alignItems = "flex-start";
        const contentH = el.scrollHeight;
        el.style.height = h;
        el.style.alignItems = a;
        return contentH;
      };
      let fs = fit.size;
      el.style.fontSize = `${fs}px`;
      el.style.height = `${rect.height}px`;
      let guard = 0;
      while (fs > MIN_FONT && guard < 60 && measure() > rect.height) {
        fs = Math.max(MIN_FONT, fs - 1);
        el.style.fontSize = `${fs}px`;
        guard += 1;
      }
      if (measure() > rect.height) {
        // 缩到可接受下限仍装不下：块高**保持原文矩形**（不能向下疯长，
        // 否则会压住下方文字块）。
        // 但也不给滚动条——截图里那种小方块没人会去滚动，出现箭头很突兀。
        // 改为：允许内容在最多少量溢出（视觉上仍落在原文区域内，
        // 因为译文块背景不透明，轻微溢出肉眼几乎不可见），不做滚动。
        // 多给半行余量，减少"最后一个字被裁"的情况；
        // 半行以内肉眼几乎看不出来，也不会压住下方块（原块高间距通常 > 半行）
        el.style.height = `${rect.height + Math.round(fs * 0.5)}px`;
        el.style.alignItems = "flex-start";
        el.style.overflow = "hidden";
      }
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [phase, overlayVisible, blocks, settings.overlay_expand, copyMode]);

  // 覆盖块矩形：一律取"选中文字的紧致包围盒"。
  // 严格对齐模式此前会做 +10% 扩张（避让重叠），但用户要求"边框由选中文字决定"，
  // 所以扩张逻辑已移除——块 = 该组 OCR 文字的并集矩形（blocks 构建时即为紧致框），
  // 差异化只体现在字号：严格对齐走饱和填充（见 fitFontSize 的 saturated）。
  const expandedRect = (
    _i: number,
    r: { x: number; y: number; width: number; height: number }
  ) => r;

  /** 复制到剪贴板并退出。按当前原/译模式，优先级：Ctrl累积片段 > 原生选区 > 全部段落 */
  const handleCopy = async () => {
    let text: string;
    if (copyMode === "translated") {
      text = blocks.map((b) => b.translation).join("\n");
    } else {
      text =
        picked.length > 0
          ? picked.map((p) => p.text).join("\n")
          : window.getSelection()?.toString().trim() ?? "";
      if (!text) {
        text = blocks.map((b) => b.original).join("\n");
      }
    }
    try {
      try {
        await navigator.clipboard.writeText(text);
      } catch {
        // 剪贴板API不可用时的降级方案
        const ta = document.createElement("textarea");
        ta.value = text;
        document.body.appendChild(ta);
        ta.select();
        document.execCommand("copy");
        document.body.removeChild(ta);
      }
      exit();
    } catch {
      setError("复制到剪贴板失败");
    }
  };

  /** 打开主窗口设置页（截图会话保留，不打断） */
  const openSettings = async () => {
    try {
      // 临时取消置顶，让主窗口设置页置顶显示（z2设置页 > z1覆盖层 > z0原屏幕）
      await win.setAlwaysOnTop(false);
      await emit("open-screenshot-settings");
    } catch (e) {
      console.error("打开设置失败:", e);
    }
  };

  const handleContextMenu = (e: React.MouseEvent) => {
    e.preventDefault();
    exit();
  };

  // ============ 渲染 ============

  return (
    <div
      className={`screenshot-root ${
        phase === "select" ? "cross-mode" : ""
      } ${phase === "result" && ctrlHeld ? "ctrl-mode" : ""}`}
      onMouseDown={handleRootMouseDown}
      onMouseMove={handleRootMouseMove}
      onMouseUp={handleRootMouseUp}
      onContextMenu={handleContextMenu}
    >
      {/* 冻结画面：触发瞬间的全屏快照铺底（框选的是静态图，动态内容所见即所得）；
        加载失败时回退实时画面 */}
      {phase === "select" && snapshotUrl && (
        <img
          className="freeze-snapshot"
          src={snapshotUrl}
          alt=""
          draggable={false}
          onError={() => setSnapshotUrl(null)}
        />
      )}

      {/* 选择/处理阶段：暗幕 + 提示（idle 待命态不渲染任何内容） */}
      {(phase === "select" || phase === "processing") && (
        <div className="dim-mask">
          {!dragging && phase === "select" && (
            <div className="hint">
              <div className="hint-main">拖动鼠标框选要翻译的区域</div>
              <div className="hint-sub">
                左键隐藏/显示翻译 · 右键退出 · ESC退出
              </div>
            </div>
          )}
          {phase === "processing" && (
            <div
              className="processing-panel"
              style={{
                left:
                  selection.width > 0
                    ? Math.min(
                        Math.max(selection.x + selection.width / 2, 130),
                        window.innerWidth - 130
                      )
                    : window.innerWidth / 2,
                top:
                  selection.height > 0
                    ? Math.min(
                        Math.max(selection.y + selection.height / 2, 70),
                        window.innerHeight - 70
                      )
                    : window.innerHeight / 2,
              }}
            >
              <span className="processing-spinner" />
              <span className="processing-text">
                {procStage === "ocr" ? "正在识别文字…" : "正在翻译…"}
              </span>
              {procSeconds > 0 && (
                <span className="processing-elapsed">{procSeconds}s</span>
              )}
              <span className="processing-sub">ESC 取消</span>
              {mtStatus && <div className="processing-sub mt-status">{mtStatus}</div>}
            </div>
          )}
        </div>
      )}

      {/* 拖动中的选区框 */}
      {dragging && selection.width > 0 && (
        <div
          className="drag-selection"
          style={{
            left: selection.x,
            top: selection.y,
            width: selection.width,
            height: selection.height,
          }}
        />
      )}

      {/* 结果/处理阶段：选区描边常驻（处理中给用户视觉锚点） */}
      {(phase === "result" || phase === "processing") && selection.width > 0 && (
        <div
          className="selection-border"
          style={{
            left: selection.x,
            top: selection.y,
            width: selection.width,
            height: selection.height,
          }}
        />
      )}

      {/* 翻译色块（1:1覆盖原文区域）
          交互：块外左键单击=隐藏/显示覆盖层；块内拖选=选中文字（原生选区）；
                双击=原生选中整段文字（与拖动同款选字）；Ctrl+双击=该段文字加入
                片段累积；复制按钮按优先级取内容 */}
      {phase === "result" &&
        overlayVisible &&
        blocks.map((b, i) => {
          // 该块本身就是译文语言 → 不铺覆盖块，保留原样（"只翻译原文部分"）
          if (b.skipOverlay) return null;
          const rect = expandedRect(i, b);
          const mode = settings.overlay_mode;
          // 菜单栏「原/译」开关同步到覆盖层：选"原"时块内显示原文，便于和底图对照
          const shown = shownBlockText(b, copyMode);
          const fit = fitFontSize(
            shown,
            rect.width,
            rect.height,
            settings.overlay_expand,
            b.sourceFontPx
          );
          return (
          <div
            key={i}
            className="block"
            ref={(el) => {
              blockEls.current[i] = el;
            }}
            onMouseDown={(e) => {
              // 记录修饰键快照（供mouseup累积片段用）
              dragWasCtrl.current = ctrlHeld;
              e.stopPropagation();
              // 双击防闪：抑制原生选词高亮（双击整段选中在onDoubleClick中处理）
              if (e.detail >= 2) e.preventDefault();
            }}
            onDoubleClick={(e) => {
              e.stopPropagation();
              const el = e.currentTarget;
              // 双击（含Ctrl+双击）：原生选中整段文字——
              // 所有选中态统一用原生贴字高亮，无描边/徽标等额外样式
              const sel = window.getSelection();
              if (!sel) return;
              sel.removeAllRanges();
              const range = document.createRange();
              range.selectNodeContents(el);
              sel.addRange(range);
              if (e.ctrlKey || e.shiftKey) {
                // Ctrl+双击：整段加入片段累积（再次同块操作=取消）
                const t = el.textContent?.trim() ?? "";
                if (t) {
                  setPicked((prev) => {
                    const idx = prev.findIndex((p) => p.whole && p.block === i);
                    if (idx >= 0) return prev.filter((_, k) => k !== idx);
                    return [
                      ...prev,
                      { text: t, block: i, whole: true, range: range.cloneRange() },
                    ];
                  });
                }
              } else {
                // 普通双击=覆盖式单选（与普通拖动一致）：清空之前累积
                setPicked([]);
              }
            }}
            style={{
              left: rect.x,
              top: rect.y,
              width: rect.width,
              height: rect.height,
              // 行距由 fitFontSize 按块尺寸自适应（1.12~1.45）
              lineHeight: fit.lineHeight,
              background:
                mode === "dark"
                  ? "rgba(17,17,17,0.94)"
                  : mode === "light"
                  ? "rgba(255,255,255,0.97)"
                  : "transparent",
              color: mode === "dark" ? "#fff" : undefined,
              boxShadow: mode === "none" ? "none" : undefined,
              textShadow:
                mode === "none"
                  ? "0 0 3px rgba(255,255,255,0.95), 0 0 6px rgba(255,255,255,0.7)"
                  : undefined,
              fontSize: fit.size,
              alignItems: b.translation.includes("\n")
                ? "flex-start"
                : "center",
              userSelect: "text",
              cursor: "text",
            }}
          >
            {shown}
          </div>
          );
        })}

      {/* 报错：错误信息在框选区域内水平垂直居中红色显示；
          框选区域过小放不下文字时改为红色圆圈感叹号 */}
      {phase === "result" && error && selection.width > 0 && (
        selection.width >= 180 && selection.height >= 70 ? (
          <div
            className="block-error"
            style={{
              left: Math.min(
                Math.max(selection.x + selection.width / 2, 170),
                window.innerWidth - 170
              ),
              top: Math.min(
                Math.max(selection.y + selection.height / 2, 60),
                window.innerHeight - 60
              ),
              maxWidth: Math.max(160, Math.min(selection.width - 16, window.innerWidth - 40)),
            }}
          >
            {error}
          </div>
        ) : (
          <div
            className="block-error-icon"
            title={error}
            style={{
              left: Math.min(
                Math.max(selection.x + selection.width / 2, 40),
                window.innerWidth - 40
              ),
              top: Math.min(
                Math.max(selection.y + selection.height / 2, 40),
                window.innerHeight - 40
              ),
            }}
          >
            !
          </div>
        )
      )}

      {/* 按键组（菜单组）：底边居中下方/上方，10%→悬停100%，可拖动；报错时也保持可用
          组件按 screenshot_components 数组顺序渲染（设置页上移/下移即生效） */}
      {phase === "result" && (!noText || error) && (
        <div
          ref={groupRef}
          className={`menu-group ${groupDragging ? "dragging" : ""} ${
            engineMenuOpen || langMenu ? "menu-open" : ""
          }`}
          style={{ left: groupPos.x, top: groupPos.y }}
          onMouseDown={handleGroupMouseDown}
        >
          {settings.screenshot_components
            .filter(
              (comp) =>
                !settings.screenshot_components_disabled.includes(comp)
            )
            .map((comp) => {
            if (comp === "lang")
              return (
            <div key={comp} className="lang-pair" onMouseDown={(e) => e.stopPropagation()}>
              {/* 原文语言不再由用户选择：一律交给 OCR 结果 + 引擎自动检测。
                  只保留"译文语言"一项（用户明确要求）。 */}
              <span className="chip-anchor">
                <button
                  className={`group-item engine ${
                    langMenu === "dst" ? "chip-expanded" : ""
                  }`}
                  onClick={() => toggleLangMenu("dst")}
                  title="选择译文语言；原文语言由 OCR 自动判断，已是该语言的块不会被翻译"
                >
                  {langName(dstLang)}
                </button>
                {langMenu === "dst" && (
                  <div
                    className="chip-pop"
                      onMouseDown={(e) => e.stopPropagation()}
                  >
                    <button
                      className={`chip-pop-item ${dstLang === "auto" ? "active" : ""}`}
                      onClick={() => handleLangSelect("dst", "auto")}
                      title="按原文语种反向：中文→英文，英文→中文（中英混排按英文处理）"
                    >
                      自动（按原文反向）
                    </button>
                    {LANGUAGES.filter((l) => l.code !== "auto").map((l) => (
                      <button
                        key={`d-${l.code}`}
                        className={`chip-pop-item ${dstLang === l.code ? "active" : ""}`}
                        onClick={() => handleLangSelect("dst", l.code)}
                      >
                        {l.name}
                      </button>
                    ))}
                  </div>
                )}
              </span>
            </div>
              );
            if (comp === "engine")
              return (
            <div key={comp} className="engine-wrap">
              <button
                className={`group-item engine ${
                  engineMenuOpen ? "chip-expanded" : ""
                }`}
                onMouseDown={(e) => e.stopPropagation()}
                onClick={() => toggleEngineMenu()}
                title="选择翻译引擎并刷新翻译"
              >
                {retranslating ? "…" : engines[engineIdx]?.name || "选择引擎"}
              </button>
              {engineMenuOpen && (
                <div
                  className="chip-pop"
                  onMouseDown={(e) => e.stopPropagation()}
                >
                  {engines.length === 0 && (
                    <div className="chip-pop-empty">无可用引擎（请到设置填写API密钥）</div>
                  )}
                  {engines.map((e, i) => (
                    <button
                      key={e.name}
                      className={`chip-pop-item ${i === engineIdx ? "active" : ""}`}
                      onMouseDown={(ev) => ev.stopPropagation()}
                      onClick={() => selectEngine(i)}
                    >
                      {e.name}
                    </button>
                  ))}
                </div>
              )}
            </div>
              );
if (comp === "copy")
              return (
            <React.Fragment key={comp}>
              <button
                className="group-item"
                onMouseDown={(e) => {
                  // 阻止点击按钮时浏览器清除原生文字选区
                  e.stopPropagation();
                  e.preventDefault();
                }}
                onClick={handleCopy}
                title={`复制（拖选文字/选中段落/全部，当前${copyMode === "original" ? "原文" : "译文"}）`}
              >
                ⧉
              </button>
              <button
                className="group-item toggle"
                onMouseDown={(e) => e.stopPropagation()}
                onClick={() => {
                  const next = copyMode === "original" ? "translated" : "original";
                  setCopyMode(next);
                  // 仅当设置为"上次"时才记住这次选择；固定模式下临时切换不污染默认值
                  if (settings.overlay_default_mode === "last") {
                    void (async () => {
                      try {
                        const s = await invoke<any>("get_app_settings");
                        s.overlay_last_mode = next;
                        await invoke("save_app_settings", { settings: s });
                      } catch {}
                    })();
                  }
                }}
                title="切换显示与复制内容：原文/译文（覆盖块同步切换）"
              >
                {copyMode === "original" ? "原" : "译"}
              </button>
            </React.Fragment>
              );            if (comp === "close")
              return (
            <button
              key={comp}
              className="group-item close"
              onMouseDown={(e) => e.stopPropagation()}
              onClick={exit}
              title="退出截图翻译（Esc）"
            >
              ×
            </button>
              );
            if (comp === "settings")
              return (
            <button
              key={comp}
              className="group-item"
              onMouseDown={(e) => e.stopPropagation()}
              onClick={openSettings}
              title="打开设置（当前会话保留）"
            >
              ⚙
            </button>
              );
            return null;
          })}
        </div>
      )}

      {noText && phase === "result" && (
        <div className="toast">未识别到文字（右键退出后重试）</div>
      )}
    </div>
  );
};

export default ScreenshotWindow;