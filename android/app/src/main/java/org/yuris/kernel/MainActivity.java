package org.yuris.kernel;

import android.app.Activity;
import android.content.Context;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.Paint;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;
import android.util.Log;
import android.view.MotionEvent;
import android.view.SurfaceView;
import android.view.View;
import android.view.ViewGroup;
import android.view.Gravity;
import android.view.Window;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import android.view.WindowManager;
import android.widget.FrameLayout;
import android.widget.ProgressBar;
import android.widget.TextView;

import java.io.File;
import java.util.ArrayList;
import java.util.List;

/**
 * 轻量验证壳：把内核 so 跑起来，帧画到 SurfaceView，触摸转成引擎输入。
 *
 * <p>刻意不引入 AndroidX / 第三方库：目标是把「同一份 yu-engine 在 Android
 * 上跑同一份游戏数据」这条链路验证通，UI 只需要能看见帧、能点。
 *
 * <p><b>线程</b>：内核是单线程的，所有 {@link NativeHost} 调用都在
 * {@link #renderLoop} 这一个线程里，主线程只发输入标志。
 *
 * <p><b>数据布局</b>：游戏数据放在 app 外置私有目录
 * {@code Android/data/org.yuris.kernel/files/game/}（adb push 即可，无需权限）：
 * <pre>
 * files/game/data.ypf      ← 数据入口（或散盘 data/ 目录）
 * files/game/yscfg.dat     ← 视口/配置
 * files/game/yu-ris.exe    ← 可选：脚本密钥扫描来源
 * files/game/fonts/*.ttf   ← 可选：游戏点名的日文字体（宿主注入）
 * </pre>
 * 存档写 {@code files/save/}。
 */
public final class MainActivity extends Activity
        implements android.view.TextureView.SurfaceTextureListener {
    static final String TAG = "yu-android";
    static final String ENTRY = "SYSTEM_START";
    /**
     * 壳内共享首选项文件名。
     *
     * <p>与 {@code SetupActivity.PREFS} 同值,但**不引用配置页的 Kotlin 类**:
     * 轻量运行时模块只编译游戏页,不把 SetupActivity/Compose 带进 APK。
     */
    static final String PREFS = "yu_kernel";
    /** 配置界面传入的目录/入口/字体(缺省则回落到 app 私有目录)。 */
    static final String EXTRA_GAME_DIR = "game_dir";
    static final String EXTRA_SAVE_DIR = "save_dir";
    static final String EXTRA_ENTRY = "entry";
    static final String EXTRA_FONT_PATH = "font_path";
    static final String EXTRA_FONT_FAMILY = "font_family";
    /** 强制字体:传入字体覆盖存档/脚本选择(等价 --font-lock);默认开。 */
    static final String EXTRA_FONT_LOCK = "font_lock";
    static final String EXTRA_BACKEND = "backend";
    static final String EXTRA_GPU_BACKEND = "gpu_backend";
    static final String EXTRA_GPU_ADAPTER = "gpu_adapter";
    /** Plan IR 解释器开关(等价 --plan-ir);省略 = 内核缺省 true。 */
    static final String EXTRA_PLAN_IR = "plan_ir";
    /** E-mote PSB body key(十进制或 0x 十六进制 u32);省略 = 不指定。 */
    static final String EXTRA_EMOTE_KEY = "emote_key";
    /** 全屏影片解码后端:auto(外置优先、失败回退内置)/ builtin / external。 */
    static final String EXTRA_MOVIE_BACKEND = "movie_backend";
    /** 数据兼容模式:auto(先严格、失败再宽松)/ strict / loose。 */
    static final String EXTRA_COMPAT_MODE = "compat_mode";
    static final String EXTRA_MATH3D_SCALE = "math3d_scale";
    /**
     * 启动时的输入方式(true = 虚拟光标,false = 直接触摸)。
     *
     * <p>由配置界面「操作方式」显式传入;游戏内右下角小圆钮只切换本次
     * 会话,不覆盖启动值,也不持久化。
     */
    static final String EXTRA_MOUSE_MODE = "mouse_mode";
    static final String EXTRA_DEBUG_LOG = "debug_log";
    /** 状态浮层开关(发布默认关)。 */
    static final String EXTRA_SHOW_HUD = "show_hud";
    /** 左下角版本角标(默认开;壳只看内核给出的版本与支持判据)。 */
    static final String EXTRA_VERSION_BADGE = "version_badge";
    /** 启动失败原因回传给配置界面。 */
    static final String EXTRA_START_ERROR = "start_error";
    /** 新增参数:文本编码路线(auto/original/gbk/big5/tunnel)。 */
    static final String EXTRA_PATCH = "patch";
    static final String EXTRA_TRANSLATE = "translate";
    /** 新增参数:存档块压缩层(zlib/snappy;空 = 自动判定)。 */
    static final String EXTRA_SAVE_CODEC = "save_codec";
    /** 新增参数:强制屏幕坐标系代号(@_SCREEN_COLOR)。 */
    static final String EXTRA_SCREEN_COLOR = "screen_color";
    /** 新增参数:强制帧率。 */
    static final String EXTRA_FPS = "fps";
    /** 性能特性:资产异步预取(等价桌面 --prefetch)。 */
    static final String EXTRA_PREFETCH = "prefetch";
    /** 手机画质:`SIZE`(官方最近邻)改双线性采样,缓解 CG/差分缩放锯齿。 */
    static final String EXTRA_BILINEAR_SCALE = "bilinear_scale";
    /** 字体缺字补全:主字体缺字时用宿主注入/系统字体补字形。 */
    static final String EXTRA_FONT_FALLBACK = "font_fallback";
    /** 高级诊断:VM opcode 逐条耗时归因。 */
    static final String EXTRA_VM_PROFILE = "vm_profile";
    /** 高级诊断:资产装载/预取计时。 */
    static final String EXTRA_ASSET_TIMING = "asset_timing";
    /** 高级诊断:tick 内部分段计时。 */
    static final String EXTRA_TICK_SPLIT = "tick_split";
    /** 高级诊断:CG 差分计时。 */
    static final String EXTRA_CG_TIMING = "cg_timing";

    /**
     * {@link NativeHost#nativeTick()} 的"游戏已结束"返回码。
     *
     * <p>与内核 {@code Lifecycle::host_code} 同值 —— 这是跨平台统一退出信号,
     * 壳不在这里再判 {@code main_finished}。
     */
    private static final int TICK_FINISHED = 1;

    /**
     * {@link NativeHost#nativeTick()} 的"宿主请求销毁"返回码。
     *
     * <p>内核在渲染线程上真正释放了会话(见内核 {@code TICK_HOST_SHUTDOWN})。
     * 必须与 {@link #TICK_FINISHED} 区分:那个要 {@code finish()} 回配置界面,
     * 而这个只退出线程 —— 此时 Activity 通常正在 {@code onDestroy} 里,
     * {@code finish()} 是重入。
     */
    private static final int TICK_HOST_SHUTDOWN = 4;

    private android.view.TextureView textureView;
    private TextView hudView;
    /** 启动加载层(内核 boot 期间盖住黑屏;spinner + 阶段文案)。 */
    private FrameLayout bootOverlay;
    private TextView bootLabel;
    /** 左下角版本角标(初始化拿到引擎版本后才显示)。 */
    private TextView versionBadgeView;
    /** 版本角标开关(配置界面「高级设置」,默认开;局内 INFO 可动态切换)。 */
    private volatile boolean showVersionBadge = true;
    private volatile boolean running;
    private Thread renderThread;
    /** 本次会话是否以"游戏正常结束"收尾(决定是否 finish 回配置界面)。 */
    private volatile boolean gameFinished;
    /** 内核会话已就绪(初始化成功)。会话在渲染线程的 thread_local 里,
     *  因此**线程必须常驻**:挂起只停泵,绝不杀线程(杀线程 = 丢会话)。 */
    private volatile boolean sessionReady;
    /** tick 失败(区别于挂起停泵;决定收尾时是否画错误屏)。 */
    private volatile boolean tickFailed;
    /** 泵闸:onPause 置 false,渲染线程空转等恢复(会话不丢);onResume 置 true。 */
    private volatile boolean pumping;
    /** GPU 后端(初始化成功且选了 wgpu)= 支持零拷贝上屏/重建。 */
    private volatile boolean gpuBackendChosen;
    /** Surface 重建待挂(零拷贝:onSurfaceTextureAvailable 置位,渲染线程消费)。 */
    private volatile boolean needsAttach;

    /**
     * 输入事件队列(主线程写、渲染线程取)。
     *
     * <p>不能只采样"当前是否按下":快速点击可能整个发生在两帧之间,采样会
     * 直接丢掉这次点击(表现为"点了没反应")。这里按顺序排队,渲染线程每帧
     * 全部取出并逐个投给内核。
     */
    private final java.util.concurrent.ConcurrentLinkedQueue<int[]> pendingInputs =
            new java.util.concurrent.ConcurrentLinkedQueue<>();
    /**
     * 队列积压计数。
     *
     * <p>`ConcurrentLinkedQueue.size()` 是 O(n) 遍历,不能在每个触摸事件上
     * 调用;这里用原子计数做上限保护(允许短暂偏差,只用于防失控)。
     */
    private final java.util.concurrent.atomic.AtomicInteger pendingCount =
            new java.util.concurrent.atomic.AtomicInteger();
    /** 被丢弃的事件数(上限保护;正常不会触发)。 */
    private volatile int inputDropped;

    private static final int EV_DOWN = 1;
    private static final int EV_UP = 0;
    /** 滚轮一格(上/下)。引擎侧是 `_MOUSE_U`/`_MOUSE_D` 的按下+抬起对。 */
    private static final int EV_WHEEL_U = 3;
    private static final int EV_WHEEL_D = 4;
    private static final int EV_CTRL_DOWN = 10;
    private static final int EV_CTRL_UP = 11;
    private static final int EV_ESC_DOWN = 12;
    private static final int EV_ESC_UP = 13;
    private static final int PANEL_WIDTH_DP = 52;
    private static final int PANEL_HEIGHT_DP = 252;
    private static final int PANEL_TOP_DP = 16;
    private static final int PANEL_RIGHT_DP = 20;
    private static final long PANEL_INTRO_HIDE_MS = 6000L;
    private static final long EDGE_HINT_AUTO_HIDE_MS = 8000L;
    private static final float PANEL_EDGE_SWIPE_DP = 8f;

    private volatile int pointerX;
    private volatile int pointerY;
    private volatile boolean pointerDirty;
    private volatile int tapCount;

    /**
     * 画面在 Surface 上的实际绘制矩形(居中、等比缩放后的位置与尺寸)。
     *
     * <p>触摸坐标必须按**这个**矩形映射回游戏视口。之前直接用 SurfaceView
     * 全尺寸做比例换算,黑边区域也被算进去 ⇒ 越靠画面边缘偏移越大(实测
     * 点菜单项落到别的项上)。
     */
    private volatile int presentLeft;
    private volatile int presentTop;
    private volatile int presentWidth;
    private volatile int presentHeight;

    /** 零拷贝上屏是否已生效(内核直接把帧送到本 Surface)。 */
    private volatile boolean zeroCopyPresent;
    /** 原生窗口 Surface(TextureView 提供;内核直接持有它的引用)。 */
    private android.view.Surface nativeSurface;

    private volatile String statusLine = "";
    /** 已提交给浮层的文本(节流用;只由渲染线程读写)。 */
    private String hudText = "";
    /** 状态浮层是否启用(壳侧开关;初始值来自传入配置,局内可动态切换)。 */
    private volatile boolean showHud;
    /** 局内打开浮层时,让渲染线程立刻刷新一次 HUD。 */
    private volatile boolean hudRefreshRequested;
    /** 调试日志是否启用(壳侧开关;关掉后不写 logcat、不落 JSONL)。 */
    private boolean debugEnabled;
    /** 虚拟鼠标模式(false = 直接触摸)。启动值由配置界面决定,游戏内可临时切换。 */
    private volatile boolean mouseMode;
    /** 虚拟鼠标在视图坐标里的位置(px)。 */
    /** 本次手势是否已经向内核投递过「按下」。 */
    private boolean pressedSent;
    /** 手势起点(视图坐标;判定点击 vs 拖动)。 */
    private float downX, downY;
    private float virtualX = -1f;
    private float virtualY = -1f;
    /** 本次触摸是否已判定为拖动(超过 touchSlop)。 */
    private boolean dragging;
    private float dragLastX, dragLastY;
    /** 手势开始时是否已有多指(用于滚动)。 */
    private boolean scrolling;
    private float wheelAccum;
    private int activePointers;
    /** 触摸态抬手后要把光标移出视口(清 hover)。主线程写、渲染线程读。 */
    private volatile boolean clearCursorAfterRelease;
    /** 光标清理已排队(下一帧执行);见帧循环里的时序说明。 */
    private boolean cursorClearPending;
    private OverlayView overlayView;
    private ControlPanel controlPanel;
    private boolean panelOpen;
    private long panelHideDelayMs;
    private boolean edgeHintVisible;
    private float edgeHintSlide = 1f;
    private android.animation.ValueAnimator edgeHintAnimator;
    private int edgeHintAnimGen;
    private boolean ctrlHeld;
    private boolean suppressTouch;
    private boolean initialPanelShown;
    private Handler uiHandler;
    private android.window.OnBackInvokedCallback platformBackCallback;
    private final Runnable panelAutoHide = () -> {
        if (panelOpen) {
            collapsePanel();
        }
    };
    private final Runnable edgeHintAutoHide = () -> {
        if (!panelOpen) {
            hideEdgeHint();
        }
    };
    private int touchSlopPx;
    /** 浮层:标签(灰)/ 数值(青)/ fps 标签与数值(加粗、更大)。 */
    private final Paint statusLabelPaint = new Paint();
    private final Paint statusValuePaint = new Paint();
    private final Paint statusFpsLabelPaint = new Paint();
    private final Paint statusFpsValuePaint = new Paint();
    /** 浮层行距与右边距(像素,初始化时按密度算)。 */
    private float statusLineHeight;
    private float statusRightMargin;
    private float statusTopMargin;
    /** 浮层底部留白。 */
    private float statusBottomMargin;
    /** 浮层左边界。 */
    private float statusLeftMargin;
    /** 浮层最大宽度(像素);0 = 按屏幕宽的 1/3 现算。 */
    private float statusMaxWidth;
    /**
     * 上屏缩放画笔。
     *
     * <p>必须带 {@code FILTER_BITMAP_FLAG}:`drawBitmap` 传 null paint 时是**最近邻**
     * 采样,800x600 非整数倍放大到屏幕会产生明显锯齿(实测读档界面文字与立绘边缘)。
     * 开双线性后同样分辨率下边缘平滑。
     */
    private final Paint presentPaint = new Paint(Paint.FILTER_BITMAP_FLAG);

    /**
     * 内核 DIALOG 的呈现器（系统对话框参考实现）。
     *
     * <p>只消费 {@link NativeHost#nativePendingDialogs()} 的 JSON，不碰
     * 引擎内部；其他壳（Compose / 画布内绘制）可以整体替换本类。
     */
    private DialogPresenter dialogPresenter;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        I18n.init(this);
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        dialogPresenter = new DialogPresenter(this);
        // 输入方式必须在建 View 之前定下来:onSurfaceTextureAvailable 会用
        // 它决定是否把虚拟光标放到画面中心。
        resolveInitialInputMode();
        uiHandler = new Handler(Looper.getMainLooper());

        // TextureView(不是 SurfaceView):它能把自己的 Surface 直接交给 wgpu
        // 做零拷贝呈现,同时允许上层叠加普通 View 做状态浮层。
        textureView = new android.view.TextureView(this);
        textureView.setSurfaceTextureListener(this);
        touchSlopPx = (int) (16 * getResources().getDisplayMetrics().density);
        textureView.addOnLayoutChangeListener((v, left, top, right, bottom,
                oldLeft, oldTop, oldRight, oldBottom) -> updateSystemGestureExclusion());
        textureView.setOnTouchListener(new View.OnTouchListener() {
            @Override
            public boolean onTouch(View view, MotionEvent event) {
                switch (event.getActionMasked()) {
                    case MotionEvent.ACTION_DOWN:
                        suppressTouch = false;
                        if (panelOpen) {
                            // 点击面板外收起悬浮层,不把这次触摸漏给游戏。
                            collapsePanel();
                            suppressTouch = true;
                            return true;
                        }
                        if (ctrlHeld) {
                            // 快进中点击画面:先松开 CTRL,本次点击不推进剧情。
                            setCtrlHeld(false);
                            suppressTouch = true;
                            return true;
                        }
                        activePointers = 1;
                        scrolling = false;
                        dragging = false;
                        pressedSent = false;
                        wheelAccum = 0f;
                        downX = event.getX();
                        downY = event.getY();
                        dragLastX = downX;
                        dragLastY = downY;
                        // 触摸态**先不发按下**:这一下可能是点击,也可能是拖动或
                        // 双指滚动的前半段。先按下会让"双指滚动"先误触发一次点击。
                        // 真正的按下在"确认拖动"或"抬手确认点击"时补发。
                        if (!mouseMode) {
                            pointerX = (int) event.getX();
                            pointerY = (int) event.getY();
                            pointerDirty = true;
                        }
                        return true;
                    case MotionEvent.ACTION_POINTER_DOWN:
                        // 第二根手指落下 = 滚动模式(整段手势不再产生点击)。
                        activePointers = event.getPointerCount();
                        scrolling = true;
                        if (!mouseMode && pressedSent) {
                            // 已经确认拖动并按下过:补一个抬起,别让键卡住。
                            enqueueInput(EV_UP);
                            pressedSent = false;
                        }
                        dragging = false;
                        wheelAccum = 0f;
                        dragLastY = averageY(event);
                        return true;
                    case MotionEvent.ACTION_MOVE:
                        if (suppressTouch) {
                            return true;
                        }
                        if (scrolling || event.getPointerCount() >= 2) {
                            scrolling = true;
                            float y = averageY(event);
                            wheelAccum += dragLastY - y;
                            dragLastY = y;
                            // 每 24dp 发一格滚轮(_MOUSE_U/_MOUSE_D)。
                            float notch = 24 * getResources().getDisplayMetrics().density;
                            while (wheelAccum >= notch) {
                                enqueueWheel(true);
                                wheelAccum -= notch;
                            }
                            while (wheelAccum <= -notch) {
                                enqueueWheel(false);
                                wheelAccum += notch;
                            }
                            return true;
                        }
                        if (mouseMode) {
                            // 拖动 = 移动虚拟鼠标(不点击)。
                            float dx = event.getX() - dragLastX;
                            float dy = event.getY() - dragLastY;
                            if (!dragging && (Math.abs(dx) > 2 || Math.abs(dy) > 2)) {
                                dragging = true;
                            }
                            if (dragging) {
                                moveVirtualCursor(dx, dy);
                            }
                        } else {
                            pointerX = (int) event.getX();
                            pointerY = (int) event.getY();
                            pointerDirty = true;
                            if (!dragging
                                    && Math.hypot(pointerX - downX, pointerY - downY) > touchSlopPx) {
                                dragging = true;
                            }
                            if (dragging && !pressedSent) {
                                // 确认是拖动:这时才按下(拖拽语义与桌面一致)。
                                enqueueInput(EV_DOWN);
                                pressedSent = true;
                            }
                            // 光标位置已经通过 pointerX/Y + pointerDirty 传下去,
                            // 不再为每个 MOVE 事件排队(旧实现排进去也没人消费)。
                        }
                        dragLastX = event.getX();
                        dragLastY = event.getY();
                        return true;
                    case MotionEvent.ACTION_UP:
                        if (suppressTouch) {
                            suppressTouch = false;
                            activePointers = 0;
                            return true;
                        }
                        activePointers = 0;
                        if (scrolling) {
                            scrolling = false;
                            return true;
                        }
                        if (mouseMode) {
                            // 没有拖动的那一次抬手 = 在虚拟光标处点击。
                            if (!dragging) {
                                pointerX = (int) virtualX;
                                pointerY = (int) virtualY;
                                pointerDirty = true;
                                enqueueInput(EV_DOWN);
                                enqueueInput(EV_UP);
                                tapCount++;
                            }
                        } else {
                            if (dragging && pressedSent) {
                                enqueueInput(EV_UP);
                            } else if (!dragging) {
                                // 没拖动过的抬手 = 一次点击:此刻补发按下+抬起。
                                pointerX = (int) event.getX();
                                pointerY = (int) event.getY();
                                pointerDirty = true;
                                enqueueInput(EV_DOWN);
                                enqueueInput(EV_UP);
                                tapCount++;
                            }
                            // 抬手后把脚本光标移出视口:否则下一屏同位置若有
                            // 按钮会保持 hover(像有个鼠标钉在那儿)。
                            clearCursorAfterRelease = true;
                        }
                        dragging = false;
                        pressedSent = false;
                        return true;
                    case MotionEvent.ACTION_CANCEL:
                        suppressTouch = false;
                        activePointers = 0;
                        scrolling = false;
                        dragging = false;
                        if (!mouseMode) {
                            if (pressedSent) {
                                enqueueInput(EV_UP);
                            }
                            pressedSent = false;
                            clearCursorAfterRelease = true;
                        }
                        return true;
                    default:
                        return true;
                }
            }
        });
        // 容器:TextureView 铺满,状态浮层叠在上层(TextView,数值着色)。
        FrameLayout container = new ShellContainer(this);
        container.addView(textureView, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT));
        hudView = new TextView(this);
        hudView.setTextColor(Color.WHITE);
        hudView.setTextSize(android.util.TypedValue.COMPLEX_UNIT_SP, 12f);
        hudView.setShadowLayer(3f, 1f, 1f, Color.BLACK);
        hudView.setPadding(dp(12), dp(10), dp(12), dp(10));
        hudView.setVisibility(View.GONE);
        FrameLayout.LayoutParams hudParams = new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
                Gravity.TOP | Gravity.START);
        container.addView(hudView, hudParams);

        // 虚拟鼠标光标(仅在鼠标模式显示;不拦截触摸)。
        overlayView = new OverlayView(this);
        overlayView.setClickable(false);
        overlayView.setFocusable(false);
        container.addView(overlayView, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT));

        // 右侧悬浮控制条:默认完全收起,从屏幕右边缘向内滑动才拉起;
        // 低透明度、可点击外部/右滑/自动收起,尽量不遮画面。
        controlPanel = new ControlPanel(this);
        FrameLayout.LayoutParams panelParams = new FrameLayout.LayoutParams(
                dp(PANEL_WIDTH_DP), dp(PANEL_HEIGHT_DP),
                Gravity.TOP | Gravity.END);
        // 固定在右上角,与上/右边缘留白,四周都不贴边。
        panelParams.setMargins(0, dp(PANEL_TOP_DP), dp(PANEL_RIGHT_DP), 0);
        controlPanel.setVisibility(View.GONE);
        controlPanel.setTranslationX(panelHiddenTranslationX());
        container.addView(controlPanel, panelParams);

        // 左下角版本角标:初始化拿到引擎版本前保持隐藏;INFO 可在局内控制。
        showHud = getIntent().getBooleanExtra(EXTRA_SHOW_HUD, false);
        showVersionBadge = getIntent().getBooleanExtra(EXTRA_VERSION_BADGE, true);
        versionBadgeView = new TextView(this);
        versionBadgeView.setTextSize(android.util.TypedValue.COMPLEX_UNIT_SP, 12f);
        versionBadgeView.setShadowLayer(3f, 1f, 1f, Color.BLACK);
        versionBadgeView.setVisibility(View.GONE);
        FrameLayout.LayoutParams badgeParams = new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
                Gravity.BOTTOM | Gravity.START);
        badgeParams.setMargins(dp(12), 0, 0, dp(8));
        container.addView(versionBadgeView, badgeParams);

        // 启动加载层:内核 boot 期间(挂 YPF/装表/初始化渲染)盖住黑屏。
        // 进度来自 NativeHost.nativeBootProgress() 的跨平台 JSON 契约;
        // 动画本身由壳负责(spinner),内核只给阶段文案。
        bootOverlay = new FrameLayout(this);
        bootOverlay.setBackgroundColor(Color.BLACK);
        bootOverlay.setClickable(true);
        bootOverlay.setFocusable(true);
        ProgressBar bootSpinner = new ProgressBar(this);
        bootSpinner.setIndeterminate(true);
        FrameLayout.LayoutParams spinnerParams = new FrameLayout.LayoutParams(
                dp(48), dp(48), Gravity.CENTER);
        spinnerParams.bottomMargin = dp(32);
        bootOverlay.addView(bootSpinner, spinnerParams);
        bootLabel = new TextView(this);
        bootLabel.setText(I18n.t("正在启动…"));
        bootLabel.setTextColor(Color.WHITE);
        bootLabel.setTextSize(android.util.TypedValue.COMPLEX_UNIT_SP, 14f);
        bootLabel.setGravity(Gravity.CENTER);
        FrameLayout.LayoutParams bootLabelParams = new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
                Gravity.CENTER);
        bootLabelParams.topMargin = dp(56);
        bootOverlay.addView(bootLabel, bootLabelParams);
        container.addView(bootOverlay, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT));

        setContentView(container);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            platformBackCallback = this::handleBackGesture;
            getOnBackInvokedDispatcher().registerOnBackInvokedCallback(
                    android.window.OnBackInvokedDispatcher.PRIORITY_DEFAULT,
                    platformBackCallback);
        }
        startBootProgressPolling();
        // 沉浸式要在 setContentView 之后:onCreate 早期 decorView 还没挂上,
        // `getInsetsController()` 会返回 null 并抛 NPE(实机崩溃已复现)。
        textureView.post(this::applyImmersiveFullscreen);

        // 浮层字号与原先一致(24f);着色只区分标签/数值,fps 仅加粗、不放大。
        float statusTextSize = 24f;

        statusLabelPaint.setAntiAlias(true);
        statusLabelPaint.setTextSize(statusTextSize);
        statusLabelPaint.setColor(Color.WHITE);
        statusLabelPaint.setShadowLayer(3f, 1f, 1f, Color.BLACK);

        statusValuePaint.setAntiAlias(true);
        statusValuePaint.setTextSize(statusTextSize);
        statusValuePaint.setColor(Color.parseColor("#7ad1ff"));
        statusValuePaint.setShadowLayer(3f, 1f, 1f, Color.BLACK);

        statusFpsLabelPaint.setAntiAlias(true);
        statusFpsLabelPaint.setTextSize(statusTextSize);
        statusFpsLabelPaint.setColor(Color.WHITE);
        statusFpsLabelPaint.setFakeBoldText(true);
        statusFpsLabelPaint.setShadowLayer(3f, 1f, 1f, Color.BLACK);

        statusFpsValuePaint.setAntiAlias(true);
        statusFpsValuePaint.setTextSize(statusTextSize);
        statusFpsValuePaint.setColor(Color.parseColor("#5ee08a"));
        statusFpsValuePaint.setFakeBoldText(true);
        statusFpsValuePaint.setShadowLayer(3f, 1f, 1f, Color.BLACK);

        statusLineHeight = statusTextSize * 1.25f;
        statusRightMargin = dp(14);
        statusLeftMargin = dp(14);
        statusTopMargin = dp(10);
        statusBottomMargin = dp(10);
        // 浮层最大宽度:屏幕宽度的 1/3。超过才换行(正常一行放得下)。
        statusMaxWidth = 0f;
    }

    // ---- TextureView 回调 ----

    /**
     * 读取启动时的输入方式。
     *
     * <p>配置界面传的 Extra 优先;缺失(adb 直接拉起 MainActivity)才回落到
     * 旧偏好。游戏内小圆钮只改本次会话,不回写这里。
     */
    private void resolveInitialInputMode() {
        mouseMode = getIntent().hasExtra(EXTRA_MOUSE_MODE)
                ? getIntent().getBooleanExtra(EXTRA_MOUSE_MODE, false)
                : getSharedPreferences(PREFS, MODE_PRIVATE)
                        .getBoolean("mouse_mode", false);
    }

    @Override
    public void onSurfaceTextureAvailable(android.graphics.SurfaceTexture surfaceTexture,
                                          int width, int height) {
        nativeSurface = new android.view.Surface(surfaceTexture);
        Log.i(TAG, "surface available " + width + "x" + height);
        // 启动即虚拟光标模式:光标先落在画面中心,否则第一次拖动从左上角
        // 起算(点击也会落到 (0,0))。
        if (mouseMode && virtualX < 0 && width > 0 && height > 0) {
            virtualX = width / 2f;
            virtualY = height / 2f;
            pointerX = (int) virtualX;
            pointerY = (int) virtualY;
            pointerDirty = true;
            if (overlayView != null) {
                overlayView.invalidate();
            }
        }
        if (sessionReady && renderThread != null && renderThread.isAlive()) {
            // 会话还在(只是 surface 重建):渲染线程下一帧重新挂 Surface。
            needsAttach = true;
            pumping = true;
        } else {
            startRenderLoop();
        }
    }

    @Override
    public void onSurfaceTextureSizeChanged(android.graphics.SurfaceTexture surfaceTexture,
                                             int width, int height) {
        NativeHost.nativeResizeSurface(Math.max(1, width), Math.max(1, height));
        updateSystemGestureExclusion();
    }

    /**
     * 右侧悬浮条手势区申请系统手势排除:避免从右边框向内滑时被系统
     * 全面屏返回手势抢走。Android 10+ 才支持,旧系统只能靠更宽热区。
     */
    private void updateSystemGestureExclusion() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q || textureView == null) {
            return;
        }
        int w = textureView.getWidth();
        int h = textureView.getHeight();
        if (w <= 0 || h <= 0) {
            return;
        }
        int left = w - Math.max(1, Math.round(dpf(PANEL_RIGHT_DP + 16f)));
        int top = Math.round(dpf(PANEL_TOP_DP + 4f));
        int bottom = Math.round(dpf(PANEL_TOP_DP + 20f + 48f + 16f));
        android.graphics.Rect strip = new android.graphics.Rect(left, top, w, bottom);
        java.util.List<android.graphics.Rect> rects =
                java.util.Collections.singletonList(strip);
        textureView.setSystemGestureExclusionRects(rects);
        View parent = (View) textureView.getParent();
        if (parent != null) {
            parent.setSystemGestureExclusionRects(rects);
        }
    }

    /** 系统返回手势(含全面屏边缘返回):不退出游戏,按两次进入逻辑开关面板。 */
    private void handleBackGesture() {
        if (panelOpen) {
            collapsePanel();
        } else if (edgeHintVisible) {
            openPanel();
        } else {
            showEdgeHint(EDGE_HINT_AUTO_HIDE_MS);
        }
    }

    @Override
    public void onBackPressed() {
        handleBackGesture();
    }

    @Override
    public boolean onSurfaceTextureDestroyed(android.graphics.SurfaceTexture surfaceTexture) {
        // 只停泵 + 放掉 Surface;会话与渲染线程保留(下次 available 重挂)。
        pumping = false;
        zeroCopyPresent = false;
        if (nativeSurface != null) {
            nativeSurface.release();
            nativeSurface = null;
        }
        return true;
    }

    @Override
    public void onSurfaceTextureUpdated(android.graphics.SurfaceTexture surfaceTexture) {
        // 内容由内核/壳绘制,这里无需动作。
    }

    @Override
    protected void onPause() {
        super.onPause();
        if (ctrlHeld) {
            setCtrlHeld(false);
        }
        if (panelOpen) {
            collapsePanel();
        }
        // 挂起 = 停时钟停泵（架构 §2.5.2 ④）。内核侧 nativeSuspend() 丢弃
        // 暂停期间的真实时间（恢复不快进）并静音；壳侧只关泵闸 ——
        // **渲染线程常驻**：会话在它的 thread_local 里,杀线程 = 丢会话 =
        // 恢复时重新 nativeInitJson,即「切后台回来游戏重启」的根因。
        // 存档已在 SAVE 刷盘的命令时刻落盘，因此这里无需额外 flush。
        NativeHost.nativeSuspend();
        pumping = false;
    }

    @Override
    protected void onResume() {
        super.onResume();
        NativeHost.nativeResume();
        if (sessionReady && renderThread != null && renderThread.isAlive()) {
            // 常驻线程还在:直接开闸续跑(会话原封不动)。
            pumping = true;
        } else if (textureView != null && textureView.isAvailable()) {
            // 冷启动/上一次真正结束过:走完整初始化。
            startRenderLoop();
        }
    }

    @Override
    protected void onDestroy() {
        // 顺序很重要:
        // 1. stopRenderLoop() 只置 running=false 并派守护线程 join,
        //    **UI 线程立即返回**(渲染线程可能正卡在 400~500ms 的 nativeTick);
        // 2. nativeShutdown() 在 UI 线程上**不会**摸会话 —— 会话在渲染线程
        //    的 thread_local 里。内核据此只登记一个销毁请求,由渲染线程自己
        //    在下一帧 tick 前释放引擎(旧实现在这里静默返回 -1,会话根本没释放)。
        dialogPresenter.dismissAll();
        hideBootLoading();
        if (uiHandler != null) {
            uiHandler.removeCallbacks(panelAutoHide);
            uiHandler.removeCallbacks(edgeHintAutoHide);
        }
        if (edgeHintAnimator != null) {
            edgeHintAnimator.cancel();
            edgeHintAnimator = null;
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU
                && platformBackCallback != null) {
            getOnBackInvokedDispatcher().unregisterOnBackInvokedCallback(platformBackCallback);
            platformBackCallback = null;
        }
        stopRenderLoop();
        NativeHost.nativeShutdown();
        super.onDestroy();
    }

    private void startRenderLoop() {
        if (running) {
            return;
        }
        running = true;
        // 冷启动必须随线程一起开泵闸:pumping 的初值是 false,不开闸的话
        // 新线程进循环就落在「挂起空转」分支,一帧都不 tick(黑屏)。
        pumping = true;
        renderThread = new Thread(this::renderLoop, "yu-render");
        renderThread.start();
    }

    /**
     * 请求停止渲染线程。
     *
     * <p><b>绝不在调用线程上 join</b>：本方法在 {@code onDestroy} 里由
     * UI 线程调用，而渲染线程可能正卡在一次 {@code nativeTick}（真机实测
     * 单帧可达 400~500ms）。旧的 {@code thread.join(2000)} 会让主线程
     * 阻塞最长 2 秒，与 ANR 的输入分发超时直接冲突 —— 用户看到的就是
     * 「程序未响应」。
     *
     * <p>这里只置退出标志并把线程引用交给一个守护线程去 join：UI 线程
     * 立即返回，渲染线程自己在下一帧看到 {@code running == false} 后收尾
     * （它会自行调用 {@code nativeShutdown}）。
     */
    private void stopRenderLoop() {
        running = false;
        final Thread thread = renderThread;
        renderThread = null;
        if (thread == null) {
            return;
        }
        Thread reaper = new Thread(() -> {
            try {
                thread.join(3000);
            } catch (InterruptedException ignored) {
                Thread.currentThread().interrupt();
            }
        }, "yu-render-reaper");
        reaper.setDaemon(true);
        reaper.start();
    }

    private void renderLoop() {
        // 会话只初始化一次:onPause 停泵后 onResume 会起新线程进本方法,
        // 若不守卫就会重新 nativeInitJson ⇒ 用户看到的「切后台回来游戏重启」。
        // 挂起/恢复期间会话一直在内核 thread-local 里,新线程直接续跑。
        // 会话只初始化一次:onPause 停泵后 onResume 会起新线程进本方法,
        // 若不守卫就会重新 nativeInitJson ⇒ 「切后台回来游戏重启」。
        // 挂起/恢复期间会话一直在内核 thread-local 里,新线程直接续跑帧循环。
        if (!sessionReady) {
        // 音频后端(oboe)需要 JavaVM + Context,必须先于引擎启动。
        NativeHost.nativeInitAndroidContext(this);
        String version = NativeHost.nativeVersion();
        Log.i(TAG, "so: " + version);

        // 数据目录:配置界面选的优先;否则 app 私有 files/game(adb 旁载路径)。
        String configured = getIntent().getStringExtra(EXTRA_GAME_DIR);
        File gameDir = configured != null ? new File(configured) : new File(getFilesDir(), "game");
        String configuredSave = getIntent().getStringExtra(EXTRA_SAVE_DIR);
        File saveDir = configuredSave != null && !configuredSave.trim().isEmpty()
                ? new File(configuredSave)
                : new File(gameDir, "save");
        String entry = getIntent().getStringExtra(EXTRA_ENTRY);
        if (entry == null || entry.trim().isEmpty()) {
            entry = ENTRY;
        }
        Log.i(TAG, "dirs: game=" + gameDir.getAbsolutePath() + " save=" + saveDir.getAbsolutePath());

        String fontPath = getIntent().getStringExtra(EXTRA_FONT_PATH);
        if (fontPath == null) {
            fontPath = "";
        }
        String fontFamily = getIntent().getStringExtra(EXTRA_FONT_FAMILY);
        if (fontFamily == null) {
            fontFamily = "";
        }
        // 走 JSON 入口:与 yu-cli 的旗标一一对应,壳只负责拼键。
        // 新增能力(禁音频/存档编码/调试模式…)只要加键,不必改 JNI 签名。
        org.json.JSONObject config = new org.json.JSONObject();
        String backend = getIntent().getStringExtra(EXTRA_BACKEND);
        String backendHint = backend;
        boolean debugLog = getIntent().getBooleanExtra(EXTRA_DEBUG_LOG, false);
        showHud = getIntent().getBooleanExtra(EXTRA_SHOW_HUD, false);
        debugEnabled = debugLog;
        // 输入方式已在 onCreate 由 resolveInitialInputMode() 定好(见那里)。
        try {
            config.put("data_root", gameDir.getAbsolutePath());
            config.put("save_root", saveDir.getAbsolutePath());
            config.put("entry", entry);
            if (backend != null && !backend.isEmpty()) {
                config.put("backend", backend);
            }
            String gpuBackend = getIntent().getStringExtra(EXTRA_GPU_BACKEND);
            if (gpuBackend != null && !gpuBackend.isEmpty()) {
                config.put("gpu_backend", gpuBackend);
            }
            String gpuAdapter = getIntent().getStringExtra(EXTRA_GPU_ADAPTER);
            if (gpuAdapter != null && !gpuAdapter.trim().isEmpty()) {
                config.put("gpu_adapter", gpuAdapter.trim());
            }
            if (getIntent().hasExtra(EXTRA_PLAN_IR)) {
                config.put("plan_ir", getIntent().getBooleanExtra(EXTRA_PLAN_IR, true));
            }
            String emoteKey = getIntent().getStringExtra(EXTRA_EMOTE_KEY);
            if (emoteKey != null && !emoteKey.trim().isEmpty()) {
                config.put("emote_key", emoteKey.trim());
            }
            // 全屏影片解码后端:缺省 auto(外置优先、失败回退内置 pl_mpeg)。
            String movieBackend = getIntent().getStringExtra(EXTRA_MOVIE_BACKEND);
            if (movieBackend != null && !movieBackend.trim().isEmpty()) {
                config.put("movie_backend", movieBackend.trim());
            }
            // 数据兼容模式:缺省 auto(先严格、失败再宽松重试)。
            String compatMode = getIntent().getStringExtra(EXTRA_COMPAT_MODE);
            if (compatMode != null && !compatMode.trim().isEmpty()) {
                config.put("compat_mode", compatMode.trim());
            }
            // 3D 缩放系数(MATH3D 位置缩放;0.474 HD 复刻 = 1.28)。
            String math3dScale = getIntent().getStringExtra(EXTRA_MATH3D_SCALE);
            if (math3dScale != null && !math3dScale.trim().isEmpty()) {
                config.put("math3d_scale", math3dScale.trim());
            }
            // 外置后端要把整段影片落临时文件(extractor 只接 fd/URI);放 app
            // cache,不污染用户可见的游戏/存档目录。
            config.put("cache_dir", getCacheDir().getAbsolutePath());
            // 隔离验证开关:传 EXTRA "audio" = false 时关音频(默认开)。
            if (!getIntent().getBooleanExtra("audio", true)) {
                config.put("audio", false);
            }
            // 诊断:抓 3 秒混音波形到 <游戏目录>/debug/audio-capture.wav。
            config.put("audio_capture_ms", 3000);
            // 纯音自测:旁路引擎,只验「环形缓冲 → oboe → 系统」这段。
            // 若纯音也爆音,故障在设备/模拟器转发,与引擎无关。
            if (getIntent().getBooleanExtra("tone", false)) {
                config.put("audio_tone", true);
            }
            if (debugLog) {
                // 日志落游戏目录,adb pull 即可取回(与 CLI --log-file 同格式)。
                config.put("log_file", new File(gameDir, "debug/yu-kernel.jsonl").getAbsolutePath());
                config.put("log_level", "verbose");
            }
            if (!fontFamily.isEmpty()) {
                config.put("font", fontFamily);
            }
            // 用户选的字体文件由内核按 data_root/fonts/ 之外的显式路径加载,
            // 这里用 font_bytes 的等价入口:先把路径告诉内核。
            if (!fontPath.isEmpty()) {
                config.put("font_file", fontPath);
            }
            config.put(
                "font_lock",
                getIntent().getBooleanExtra(EXTRA_FONT_LOCK, true)
            );
            // ---- 新增参数(与 CLI 旗标一一对应;缺省不写键 = 用内核缺省) ----
            // 文本编码路线:汉化补丁的整包编码(原版/GBK/Big5/CP949/CP1252/UTF-8/SJIS 隧道)。
            String patch = getIntent().getStringExtra(EXTRA_PATCH);
            if (patch != null && !patch.trim().isEmpty()) {
                config.put("patch", patch.trim());
            }
            // 运行时翻译文件(translate.json 绝对路径);缺省不装载。
            String translate = getIntent().getStringExtra(EXTRA_TRANSLATE);
            if (translate != null && !translate.trim().isEmpty()) {
                config.put("translate", translate.trim());
            }
            // 存档块压缩层(只影响写盘;读侧始终按实际流分流)。
            String saveCodec = getIntent().getStringExtra(EXTRA_SAVE_CODEC);
            if (saveCodec != null && !saveCodec.trim().isEmpty()) {
                config.put("save_codec", saveCodec.trim());
            }
            // 视口像素格式代号(@_SCREEN_COLOR);0 = 不覆盖。
            int screenColor = getIntent().getIntExtra(EXTRA_SCREEN_COLOR, 0);
            if (screenColor > 0) {
                config.put("screen_color", screenColor);
            }
            // 帧率(@_FPS 语义);0 = 不覆盖(用内核缺省 60)。
            int fps = getIntent().getIntExtra(EXTRA_FPS, 0);
            if (fps > 0) {
                config.put("fps", fps);
            }
            // 性能特性开关(默认关;壳界面显式开启才写 true)。
            if (getIntent().getBooleanExtra(EXTRA_PREFETCH, false)) {
                config.put("prefetch", true);
            }
            if (getIntent().getBooleanExtra(EXTRA_BILINEAR_SCALE, false)) {
                config.put("bilinear_scale", true);
            }
            if (getIntent().getBooleanExtra(EXTRA_FONT_FALLBACK, false)) {
                config.put("font_fallback", true);
            }
            if (getIntent().getBooleanExtra(EXTRA_VM_PROFILE, false)) {
                config.put("vm_profile", true);
            }
            if (getIntent().getBooleanExtra(EXTRA_ASSET_TIMING, false)) {
                config.put("asset_timing", true);
            }
            if (getIntent().getBooleanExtra(EXTRA_TICK_SPLIT, false)) {
                config.put("tick_split", true);
            }
            if (getIntent().getBooleanExtra(EXTRA_CG_TIMING, false)) {
                config.put("cg_timing", true);
            }
        } catch (org.json.JSONException error) {
            Log.e(TAG, "config build failed", error);
        }
        // GPU 模式在部分环境(尤其 Android 模拟器的 gfxstream Vulkan)会在
        // 首次提交时于驱动内部 SIGSEGV —— 那是进程级崩溃,Java 侧 try/catch
        // 接不住。所以启动前先探测:已知不支持的环境直接提示并留在配置界面。
        // 只有当"模拟器 + 明确要求 Vulkan"时才拦(驱动实测 SIGSEGV)。
        // GLES 与 auto(先 GLES)在模拟器上可用,不拦。
        String gpuBackendHint = getIntent().getStringExtra(EXTRA_GPU_BACKEND);
        if ("wgpu".equals(backendHint) && "vulkan".equals(gpuBackendHint)
                && isEmulator()) {
            Log.w(TAG, "模拟器 Vulkan 驱动会在 vkQueueSubmit 崩溃,已阻止");
            statusLine = I18n.t("模拟器的 Vulkan 驱动有缺陷(会崩溃),请选 GLES 或自动");
            setResultAndReturn();
            return;
        }
        Log.i(TAG, "font-config: font_file='" + config.optString("font_file", "")
                + "' font='" + config.optString("font", "")
                + "' lock=" + config.optBoolean("font_lock", true)
                + " fallback=" + config.optBoolean("font_fallback", false)
                + " game=" + gameDir.getAbsolutePath());
        String init = NativeHost.nativeInitJson(config.toString());
        Log.i(TAG, "init: " + init);
        // GPU 后端下尝试零拷贝上屏:把 TextureView 的 Surface 交给内核。
        // 失败不致命 —— 保持 Bitmap 路径,只是帧率低一些。
        if (init.startsWith("OK") && init.contains("backend=wgpu")) {
            gpuBackendChosen = true;
            if (nativeSurface != null && nativeSurface.isValid()) {
                int attached = NativeHost.nativeAttachSurface(nativeSurface);
                zeroCopyPresent = attached == 0;
                NativeHost.nativeResizeSurface(
                        Math.max(1, textureView.getWidth()),
                        Math.max(1, textureView.getHeight()));
                Log.i(TAG, zeroCopyPresent
                        ? "zero-copy present: ON"
                        : "zero-copy present: OFF(" + NativeHost.nativeStatus() + ")");
            } else {
                Log.w(TAG, "zero-copy present: 没有有效 Surface");
            }
        }
        if (init.startsWith("ERR")) {
            hideBootLoading();
            statusLine = init;
            // 启动失败也在游戏界面（MainActivity）弹:内核已把原因放进
            // `source=host` 的 DIALOG 快照。先 publish 再挂“全部确认”回调，
            // 避免首帧快照未到就把 Activity 提前 finish；用户点 OK 后才回
            // 配置页。没有可呈现原因时才退回错误屏。
            String dialogs = NativeHost.nativePendingDialogs();
            if (!dialogs.isEmpty()) {
                dialogPresenter.publish(dialogs);
                dialogPresenter.setAllDismissedListener(this::setResultAndReturn);
            } else {
                drawError();
            }
            return;
        }
        sessionReady = true;
        // 版本角标:内核摘要带 yuris=<版本名> yuris_supported=<0|1>,
        // 支持绿/不支持红;开关关掉时不显示。
        updateVersionBadge(init);
        } // if (!sessionReady) —— 一次性初始化结束

        int[] pixels = new int[0];
        int frameW = 0;
        int frameH = 0;
        Bitmap bitmap = null;
        /** 内核已在本线程释放会话(TICK_HOST_SHUTDOWN)⇒ 收尾不再重复 shutdown。 */
        boolean releasedByHost = false;
        /** 上次发布的 DIALOG JSON(只在本线程读写;变化时才转 UI 线程)。 */
        String lastDialogJson = "";
        /** 是否有待答 DIALOG:模态期抑制游戏输入(桌面 release_all 同口径)。 */
        boolean dialogPending = false;
        // 帧节拍:按配置界面的帧率上限换算成纳秒。截止时间用**绝对帧时基**
        // 逐帧累加:Thread.sleep 的唤醒误差会在下一帧被补回来,平均帧率
        // 才能贴住目标。旧实现按“本帧工作耗时”相对补眠,每帧都重新吃一次
        // 唤醒误差,60fps 实测只能到 56~59。
        final int targetFps = Math.max(15, Math.min(240,
                getIntent().getIntExtra(EXTRA_FPS, 60)));
        long frameNanos = 1_000_000_000L / Math.max(1, targetFps);
        long nextFrameNanos = System.nanoTime();
        long fpsWindowStart = SystemClock.elapsedRealtime();
        int fpsFrames = 0;
        double fps = 0.0;

        while (running) {
            // 泵闸关闭(挂起/无 surface):空转轻睡,不 tick —— 会话原样保留。
            if (!pumping) {
                if (!running) {
                    break; // onDestroy 请求退线程:走循环后的真正收尾。
                }
                // 挂起期间仍要响应销毁请求:ON_DESTROY 会先 stopRenderLoop()
                // 置 running=false(上面已 break),但如果销毁请求是在
                // 「已经挂起」的状态下登记的,这里靠 nativeTakeShutdownRequest()
                // 把它消费掉 —— 否则会话永远不释放(内核的销毁请求只在 tick
                // 里被取走,而挂起时根本不 tick)。
                if (NativeHost.nativeTakeShutdownRequest() == TICK_HOST_SHUTDOWN) {
                    releasedByHost = true;
                    break;
                }
                SystemClock.sleep(30); // 挂起空转;恢复后从这里继续 tick。
                continue;
            }
            // Surface 重建(后台回来/旋转):渲染线程上重新零拷贝挂载。
            if (needsAttach && gpuBackendChosen) {
                needsAttach = false;
                if (nativeSurface != null && nativeSurface.isValid()) {
                    int attached = NativeHost.nativeAttachSurface(nativeSurface);
                    zeroCopyPresent = attached == 0;
                    NativeHost.nativeResizeSurface(
                            Math.max(1, textureView.getWidth()),
                            Math.max(1, textureView.getHeight()));
                    Log.i(TAG, zeroCopyPresent ? "zero-copy re-attach ON" : "zero-copy re-attach OFF");
                }
            }
            long started = SystemClock.elapsedRealtime();
            // 输入先于 tick 注入:让本次 tick 立刻消费点击(旧实现 tick 后
            // 才把 DOWN/UP 投给内核,内核要下一帧才消费,最坏多等 ~2 帧≈33ms)。
            if (frameW > 0 && frameH > 0 && !dialogPending) {
                injectPendingInputs(frameW, frameH);
            }
            int tickResult = NativeHost.nativeTick();
            if (tickResult == TICK_HOST_SHUTDOWN) {
                // 内核已在渲染线程上释放会话(壳的 onDestroy 请求)。
                // 只退线程:此时 Activity 正在销毁,不能 finish()。
                Log.i(TAG, "session released by host shutdown request");
                dialogPresenter.dismissAll();
                gameFinished = false;
                tickFailed = false;
                releasedByHost = true;
                break;
            }
            if (tickResult == TICK_FINISHED) {
                // 游戏正常结束(脚本 END 或主脚本走完):收尾并回到配置界面,
                // 不把用户的进程留着空转。这是所有宿主共用的退出判据
                // (内核 `Lifecycle::host_code`),不在这里另判 main_finished。
                Log.i(TAG, "game finished: " + NativeHost.nativeStatus());
                dialogPresenter.dismissAll();
                gameFinished = true;
                break;
            }
            if (tickResult != 0) {
                // 内核在失败前已把原因放进同一份 DIALOG 快照(source=host);
                // 这里**不能** dismissAll,否则错误框还没呈现就被丢掉。
                statusLine = NativeHost.nativeStatus();
                Log.e(TAG, "tick failed: " + statusLine);
                tickFailed = true;
                break;
            }

            // 内核 DIALOG:脚本已挂起在内核侧,壳负责呈现/回答。快照是
            // 跨线程只读副本(每次成功 tick 后刷新);这里只在 JSON 变化时
            // 转 UI 线程,稳态每帧只有一次字符串比较。
            String dialogJson = NativeHost.nativePendingDialogs();
            if (!dialogJson.equals(lastDialogJson)) {
                lastDialogJson = dialogJson;
                boolean pending = !dialogJson.isEmpty();
                if (pending && !dialogPending) {
                    // 模态出现前已排队的触摸不能再落到游戏里(桌面
                    // `release_all` 同口径);系统对话框会挡住后续触摸。
                    pendingInputs.clear();
                    pendingCount.set(0);
                    pointerDirty = false;
                    // 只记状态，不记 JSON：其中含 DEFSTR（存档名/玩家输入）
                    // 与正文，release 构建下 logcat 也会留下这些内容。
                    Log.i(TAG, "DIALOG pending");
                }
                dialogPending = pending;
                dialogPresenter.publish(dialogJson);
            }
            if (dialogPending) {
                // 模态期游戏不接受输入(桌面 release_all 同口径):清掉排队
                // 事件,避免回答后它们突然落到游戏里。
                pendingInputs.clear();
                pendingCount.set(0);
                pointerDirty = false;
                clearCursorAfterRelease = false;
                cursorClearPending = false;
            }

            // Recoverable 警告不弹给用户(2026-11-25 主人政策:只有真正的
            // 崩溃才提示);它们只留在 logcat / 诊断日志里,不抢游戏焦点。
            int[] size = NativeHost.nativeFrameSize();
            if (size.length >= 2 && (size[0] != frameW || size[1] != frameH)) {
                frameW = size[0];
                frameH = size[1];
                // 尺寸变了:旧缓冲作废,按当前上屏路径按需重建(见下)。
                pixels = new int[0];
                bitmap = null;
            }
            // 零拷贝上屏:内核已经把这一帧直接送到 Surface,壳不再读回像素,
            // 也不再画 Bitmap(省掉每帧 1.9MB 拷贝与一次整屏上传)。
            boolean needPixels = !zeroCopyPresent;
            if (needPixels) {
                // 只有 CPU 回退路径才分配整帧缓冲。旧实现对零拷贝路径也
                // 建 Bitmap + int[](1080p 约 16MB),却从不使用。
                if (frameW > 0 && frameH > 0
                        && (bitmap == null || bitmap.getWidth() != frameW
                            || bitmap.getHeight() != frameH)) {
                    pixels = new int[frameW * frameH];
                    bitmap = Bitmap.createBitmap(frameW, frameH, Bitmap.Config.ARGB_8888);
                }
                if (bitmap != null) {
                    NativeHost.nativeCopyFrame(pixels);
                    bitmap.setPixels(pixels, 0, frameW, 0, 0, frameW, frameH);
                }
            } else {
                // 零拷贝生效:整帧 Java 缓冲立即释放,不占着堆等 GC。
                if (bitmap != null || pixels.length != 0) {
                    pixels = new int[0];
                    bitmap = null;
                }
                // 画面由内核直接写入 Surface,壳不画 Bitmap,
                // 但触摸映射矩形仍要按同样的 letterbox 规则更新。
                updatePresentRect(textureView.getWidth(), textureView.getHeight(),
                        frameW, frameH);
            }
            if (zeroCopyPresent || (bitmap != null && pixels.length > 0)) {
                if (needPixels) {
                    present(bitmap);
                }
            }

            fpsFrames++;
            long now = SystemClock.elapsedRealtime();
            if (now - fpsWindowStart >= 1000) {
                fps = fpsFrames * 1000.0 / (now - fpsWindowStart);
                fpsFrames = 0;
                fpsWindowStart = now;
                // 发布模式:浮层关、调试日志关 ⇒ 一次 nativeStatus() 都不调,
                // 也不写 logcat。状态串要拼十几个 format 并取诊断/阶段计数,
                // 对一个正常运行的游戏是纯开销。
                if (showHud || debugEnabled) {
                    // 只有开了调试日志才向内核要整条状态串(它要拼十几个
                    // format、取诊断与渲染阶段计数);只开浮层时仅显示帧率。
                    String nativeText = debugEnabled ? NativeHost.nativeStatus() : "";
                    if (showHud) {
                        // 发布观感:浮层默认只显示帧率;开了调试日志才铺全量计数。
                        statusLine = debugEnabled
                                ? String.format("fps=%.1f %s taps=%d dropped=%d",
                                        fps, nativeText, tapCount, inputDropped)
                                : String.format("fps=%.1f", fps);
                        updateHud(false);
                    }
                    if (debugEnabled) {
                        Log.i(TAG, nativeText + " fps=" + String.format("%.1f", fps)
                                + " taps=" + tapCount + " dropped=" + inputDropped);
                    }
                }
            }
            if (hudRefreshRequested) {
                hudRefreshRequested = false;
                if (showHud) {
                    String nativeText = debugEnabled ? NativeHost.nativeStatus() : "";
                    statusLine = debugEnabled
                            ? String.format("fps=%.1f %s taps=%d dropped=%d",
                                    fps, nativeText, tapCount, inputDropped)
                            : String.format("fps=%.1f", fps);
                    updateHud(true);
                }
            }

            // 帧调度:绝对帧时基。每帧把 deadline 推一个 frameNanos,睡到
            // 该时刻;sleep 唤醒晚了的误差下一帧自动补回。
            //
            // 若落后超过一整帧(单帧工作 17~20ms、120fps 目标等),**丢弃
            // 欠账**把 deadline 拉回 now:不累计雪崩,也不锁死在下一个槽位。
            nextFrameNanos += frameNanos;
            long nowNanos = System.nanoTime();
            long remaining = nextFrameNanos - nowNanos;
            if (remaining > 0) {
                sleepUntil(nextFrameNanos);
            } else if (-remaining > frameNanos) {
                nextFrameNanos = System.nanoTime();
            }
        }
        // 循环退出原因分流:
        // - stopRenderLoop()(onDestroy 等)⇒ 会话随线程终止,真正收尾。
        // - 游戏结束 / tick 失败 ⇒ 真正收尾。
        // (挂起不再走这里:泵闸关闭时线程只在 while 里空转,不会退出。)
        if (!running && !gameFinished && !tickFailed) {
            Log.i(TAG, "render loop stopped by host (session torn down)");
        }
        // 失败对话框必须在 shutdown 之前取走:shutdown 会清空全局快照。
        String failureDialogsJson = tickFailed ? NativeHost.nativePendingDialogs() : "";
        // 内核已经在本线程上释放过会话(TICK_HOST_SHUTDOWN)时不能再调一次:
        // 那会在已空槽的线程上再登记一个销毁请求,而没有人会消费它 ⇒
        // 下次启动的第一帧就被它销毁。
        if (!releasedByHost) {
            NativeHost.nativeShutdown();
        }
        sessionReady = false;
        Log.i(TAG, "render loop stopped");
        if (tickFailed) {
            if (!failureDialogsJson.isEmpty()) {
                // 错误/panic 与脚本 DIALOG 走同一个呈现器:先 publish 让
                // 快照进入队列,再挂“全部确认后回配置页”的回调。
                dialogPresenter.publish(failureDialogsJson);
                dialogPresenter.setAllDismissedListener(this::setResultAndReturn);
            } else {
                // 内核没给可呈现的原因(理论上不应发生):保留旧错误屏兜底。
                drawError();
            }
        }
        if (gameFinished) {
            // 回到配置界面(同一任务栈):用户可以从那里再启动或退出 app。
            runOnUiThread(this::finish);
        }
    }


    /**
     * 全屏沉浸:隐藏状态栏与导航栏,并允许内容延伸到系统栏区域。
     *
     * <p>不做这一步时,导航栏会占掉底部一条,画面按可用区域居中后底部留黑边
     * (实机截图确认)。游戏是 4:3,宽屏上左右仍会有黑边,这是正确行为;
     * 但底部那一条属于系统栏,必须让出去。
     */
    /**
     * 启动期间轮询内核阶段进度;动画由壳负责,内核只给 active/stage/detail。
     *
     * <p>初始化和渲染在渲染线程,UI 线程必须保持响应,否则黑屏期间连
     * spinner 都不会转。轮询到 active=false / 会话就绪即隐藏。
     */
    private void startBootProgressPolling() {
        Handler handler = new Handler(Looper.getMainLooper());
        Runnable poll = new Runnable() {
            @Override
            public void run() {
                if (sessionReady || bootOverlay == null) {
                    hideBootLoading();
                    return;
                }
                try {
                    String json = NativeHost.nativeBootProgress();
                    if (json != null && !json.isEmpty()) {
                        org.json.JSONObject progress = new org.json.JSONObject(json);
                        if (!progress.optBoolean("active", false)) {
                            // boot 阶段结束但首帧/上屏还没就绪:继续转,
                            // 避免又露出一段黑屏。
                            if (bootLabel != null) {
                                bootLabel.setText(I18n.t("正在准备画面…"));
                            }
                        } else {
                            String detail = progress.optString("detail", "");
                            if (!detail.isEmpty() && bootLabel != null) {
                                bootLabel.setText(detail);
                            }
                        }
                    }
                } catch (Throwable error) {
                    // 进度是纯展示,解析失败不能影响启动。
                    Log.w(TAG, "boot progress parse failed", error);
                }
                handler.postDelayed(this, 150);
            }
        };
        handler.post(poll);
    }

    private void hideBootLoading() {
        if (Looper.myLooper() != Looper.getMainLooper()) {
            runOnUiThread(this::hideBootLoading);
            return;
        }
        if (bootOverlay != null) {
            bootOverlay.setVisibility(View.GONE);
            bootOverlay = null;
            bootLabel = null;
        }
        // 首次进入游戏:自动展示一次悬浮条(告诉用户入口),随后收起。
        if (sessionReady && !initialPanelShown && !isFinishing() && !isDestroyed()) {
            initialPanelShown = true;
            if (uiHandler != null) {
                uiHandler.postDelayed(() -> {
                    if (running && !panelOpen && !isFinishing() && !isDestroyed()) {
                        openPanel(PANEL_INTRO_HIDE_MS);
                    }
                }, 350);
            }
        }
    }

    private void applyImmersiveFullscreen() {
        Window window = getWindow();
        window.addFlags(WindowManager.LayoutParams.FLAG_FULLSCREEN);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            window.setDecorFitsSystemWindows(false);
            WindowInsetsController controller = window.getInsetsController();
            if (controller != null) {
                controller.hide(WindowInsets.Type.systemBars());
                controller.setSystemBarsBehavior(
                        WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE);
            } else if (window.getDecorView().isAttachedToWindow()) {
                // 已挂载但拿不到控制器的设备:退回旧 API。
                applyLegacyFullscreen(window);
            }
        } else {
            applyLegacyFullscreen(window);
        }
    }

    /** 旧 API(< R)的全屏标志;也作为新 API 取不到控制器时的退路。 */
    private void applyLegacyFullscreen(Window window) {
        window.getDecorView().setSystemUiVisibility(
                View.SYSTEM_UI_FLAG_FULLSCREEN
                        | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
                        | View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY
                        | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                        | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
                        | View.SYSTEM_UI_FLAG_LAYOUT_STABLE);
    }

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        // 用户滑出系统栏后需要重新隐藏(immersive 的常规做法)。
        if (hasFocus && getWindow().getDecorView().isAttachedToWindow()) {
            applyImmersiveFullscreen();
        }
    }

    /**
     * 把壳排队的光标/触摸事件注入内核(必须在 nativeTick() 之前调用)。
     *
     * <p>旧实现放在 tick 之后,内核要到下一帧 tick 才消费,点击→语音
     * 凭空多等 1~2 帧(~17~33ms)。
     */
    private void injectPendingInputs(int frameW, int frameH) {
        int pLeft = presentLeft;
        int pTop = presentTop;
        int pWidth = Math.max(1, presentWidth);
        int pHeight = Math.max(1, presentHeight);
        boolean moved = pointerDirty;
        if (moved) {
            pointerDirty = false;
        }
        boolean anyInput = moved || !pendingInputs.isEmpty();
        if (cursorClearPending && !mouseMode) {
            cursorClearPending = false;
            if (!anyInput) {
                NativeHost.nativeSetCursor(-1, -1);
            }
        }
        if (anyInput) {
            int relX = pointerX - pLeft;
            int relY = pointerY - pTop;
            int vx = clamp(relX * frameW / pWidth, 0, frameW - 1);
            int vy = clamp(relY * frameH / pHeight, 0, frameH - 1);
            NativeHost.nativeSetCursor(vx, vy);
        }
        int[] input;
        while ((input = pendingInputs.poll()) != null) {
            pendingCount.decrementAndGet();
            switch (input[0]) {
                case EV_DOWN:
                    NativeHost.nativeSetInput("MOUSE_L", true);
                    break;
                case EV_UP:
                    NativeHost.nativeSetInput("MOUSE_L", false);
                    break;
                case EV_WHEEL_U:
                    // 按下+抬起=一帧脉冲(引擎会把抬起延到下一帧,
                    // 保证脚本至少看到一次按下)。
                    NativeHost.nativeSetInput("MOUSE_U", true);
                    NativeHost.nativeSetInput("MOUSE_U", false);
                    break;
                case EV_WHEEL_D:
                    NativeHost.nativeSetInput("MOUSE_D", true);
                    NativeHost.nativeSetInput("MOUSE_D", false);
                    break;
                case EV_CTRL_DOWN:
                    NativeHost.nativeSetInput("KEY_CTRL", true);
                    break;
                case EV_CTRL_UP:
                    NativeHost.nativeSetInput("KEY_CTRL", false);
                    break;
                case EV_ESC_DOWN:
                    NativeHost.nativeSetInput("KEY_ESC", true);
                    break;
                case EV_ESC_UP:
                    NativeHost.nativeSetInput("KEY_ESC", false);
                    break;
                default:
                    // 未知事件:忽略(光标移动不排队,见触摸处理)。
                    break;
            }
        }
        // 触摸态抬手后把脚本光标移出视口(等价"鼠标离开窗口"),避免换屏
        // 后同位置按钮一直 hover;在本次点击被 tick 消费后的下一帧生效。
        if (clearCursorAfterRelease && !mouseMode) {
            clearCursorAfterRelease = false;
            cursorClearPending = true;
        }
    }

    /**
     * 计算游戏画面在窗口里的实际矩形(居中 + 等比缩放)。
     *
     * <p>零拷贝与 Bitmap 两条路径都必须用它更新触摸映射矩形 —— 否则
     * `presentLeft/Width` 保持初值 0,触摸坐标会被钳到 (0,0),表现为
     * 「输入完全没用」(实机已复现)。
     */
    private void updatePresentRect(int windowWidth, int windowHeight, int viewportWidth,
                                   int viewportHeight) {
        if (windowWidth <= 0 || windowHeight <= 0 || viewportWidth <= 0 || viewportHeight <= 0) {
            return;
        }
        float scale = Math.min(
                (float) windowWidth / viewportWidth,
                (float) windowHeight / viewportHeight);
        int dw = Math.round(viewportWidth * scale);
        int dh = Math.round(viewportHeight * scale);
        presentLeft = (windowWidth - dw) / 2;
        presentTop = (windowHeight - dh) / 2;
        presentWidth = dw;
        presentHeight = dh;
    }

    private void present(Bitmap bitmap) {
        // 无窗口/无 GPU 纹理时的 RGBA 兼容路径:把整帧 Bitmap 画到 TextureView 的 Canvas。
        Canvas canvas;
        try {
            canvas = textureView.lockCanvas();
        } catch (Exception error) {
            Log.w(TAG, "lockCanvas failed: " + error);
            return;
        }
        if (canvas == null) {
            return;
        }
        try {
            // 触摸映射与绘制用同一个矩形,二者不能各算一套。
            int sw = canvas.getWidth();
            int sh = canvas.getHeight();
            updatePresentRect(sw, sh, bitmap.getWidth(), bitmap.getHeight());
            int left = presentLeft;
            int top = presentTop;
            int dw = presentWidth;
            int dh = presentHeight;
            canvas.drawColor(Color.BLACK);
            canvas.drawBitmap(bitmap, null,
                    new android.graphics.Rect(left, top, left + dw, top + dh), presentPaint);
        } finally {
            textureView.unlockCanvasAndPost(canvas);
        }
    }

    /**
     * 刷新状态浮层(TextView + Spannable)。
     *
     * <p>用 TextView 而不是往画面上画字:零拷贝上屏时画面由内核直接写到
     * Surface,壳无法在其上叠 Canvas,只能叠普通 View。Spannable 正好实现
     * 「只有数值变色」——标签保持白色,fps 数值加粗。
     */
    private void updateHud() {
        updateHud(false);
    }

    private void updateHud(boolean force) {
        if (hudView == null) {
            return;
        }
        // 渲染线程不能直接摸 View(Android 会抛 CalledFromWrongThread);
        // 且状态行每秒才更新一次,这里按"同一份文本只提交一次"节流,
        // 避免每帧都往主线程丢一条 Runnable。
        String text = statusLine;
        if (!force && text.equals(hudText)) {
            return;
        }
        hudText = text;
        runOnUiThread(() -> applyHudText(text));
    }

    /** 局内动态开关额外信息:同时控制 FPS/调试浮层与左下角版本角标。 */
    private void toggleHud() {
        boolean next = !(showHud || showVersionBadge);
        showHud = next;
        showVersionBadge = next;
        if (showHud) {
            hudRefreshRequested = true;
        } else if (hudView != null) {
            runOnUiThread(() -> {
                if (hudView != null) {
                    hudView.setVisibility(View.GONE);
                }
            });
        }
        if (versionBadgeView != null) {
            runOnUiThread(this::applyVersionBadgeVisibility);
        }
        if (controlPanel != null) {
            controlPanel.invalidate();
        }
    }

    /** 按当前版本角标开关刷新左下角角标可见性(主线程)。 */
    private void applyVersionBadgeVisibility() {
        if (versionBadgeView == null) {
            return;
        }
        boolean hasText = versionBadgeView.getText() != null
                && versionBadgeView.getText().length() > 0;
        versionBadgeView.setVisibility(showVersionBadge && hasText
                ? View.VISIBLE : View.GONE);
    }

    /** 真正更新 TextView(主线程)。 */
    private void applyHudText(String text) {
        if (hudView == null) {
            return;
        }
        if (text.isEmpty()) {
            hudView.setVisibility(View.GONE);
            return;
        }
        List<StatusItem> items = StatusItem.parse(text);
        if (items.isEmpty()) {
            hudView.setVisibility(View.GONE);
            return;
        }
        android.text.SpannableStringBuilder builder = new android.text.SpannableStringBuilder();
        for (StatusItem item : items) {
            int labelStart = builder.length();
            if (!item.label.isEmpty()) {
                builder.append(item.label).append('=');
            }
            int valueStart = builder.length();
            builder.append(item.value);
            int valueEnd = builder.length();
            builder.append(' ');

            if (!item.label.isEmpty()) {
                builder.setSpan(
                        new android.text.style.ForegroundColorSpan(Color.WHITE),
                        labelStart, valueStart,
                        android.text.Spannable.SPAN_EXCLUSIVE_EXCLUSIVE);
            }
            builder.setSpan(
                    new android.text.style.ForegroundColorSpan(
                            item.fps ? Color.parseColor("#5ee08a") : Color.parseColor("#7ad1ff")),
                    valueStart, valueEnd,
                    android.text.Spannable.SPAN_EXCLUSIVE_EXCLUSIVE);
            if (item.fps) {
                builder.setSpan(
                        new android.text.style.StyleSpan(android.graphics.Typeface.BOLD),
                        valueStart, valueEnd,
                        android.text.Spannable.SPAN_EXCLUSIVE_EXCLUSIVE);
            }
        }
        hudView.setText(builder);
        hudView.setVisibility(View.VISIBLE);
    }

    /**
     * 左下角版本角标:显示内核给出的 YU-RIS 版本名。
     *
     * <p>支持判据来自内核(启动摘要 {@code yuris_supported=0|1}),壳只负责
     * 着色:支持绿、不支持红。旧 so 没有该字段时保持隐藏。
     */
    private void updateVersionBadge(String init) {
        if (versionBadgeView == null) {
            return;
        }
        String version = summaryField(init, "yuris");
        if (version == null || version.isEmpty()) {
            return;
        }
        int color = "1".equals(summaryField(init, "yuris_supported"))
                ? Color.parseColor("#5ee08a")
                : Color.parseColor("#ff4d4f");
        runOnUiThread(() -> {
            versionBadgeView.setText("YU-RIS " + version);
            versionBadgeView.setTextColor(color);
            applyVersionBadgeVisibility();
        });
    }

    /** 从内核 `key=value` 摘要串里取一个字段(空白分隔)。 */
    private static String summaryField(String line, String key) {
        if (line == null) {
            return null;
        }
        String prefix = key + "=";
        for (String token : line.trim().split("[ \t]+")) {
            if (token.startsWith(prefix)) {
                return token.substring(prefix.length());
            }
        }
        return null;
    }

    /** 浮层一项:`k=v`。 */
    private static final class StatusItem {
        final String label;
        final String value;
        final boolean fps;

        StatusItem(String label, String value, boolean fps) {
            this.label = label;
            this.value = value;
            this.fps = fps;
        }

        /**
         * 把引擎状态串拆成词(含 `=` 的拆成键值;`fps` 标记为加粗)。
         */
        static List<StatusItem> parse(String line) {
            List<StatusItem> items = new ArrayList<>();
            for (String token : line.trim().split("[ 	]+")) {
                if (token.isEmpty()) {
                    continue;
                }
                int eq = token.indexOf('=');
                if (eq <= 0) {
                    continue;
                }
                items.add(new StatusItem(
                        token.substring(0, eq), token.substring(eq + 1), "fps".equals(token.substring(0, eq))));
            }
            return items;
        }
    }

    /** 画失败屏:居中红色 ERROR + 清楚的原因 + 返回提示。 */
    private void drawError() {
        Canvas canvas;
        try {
            canvas = textureView.lockCanvas();
        } catch (Exception error) {
            return;
        }
        if (canvas == null) {
            return;
        }
        try {
            canvas.drawColor(Color.BLACK);
            int width = canvas.getWidth();
            int height = canvas.getHeight();
            float centerX = width / 2f;
            float margin = dp(28);
            float maxWidth = Math.max(dp(160), width - margin * 2);

            String reason = statusLine == null ? "" : statusLine.trim();
            // 内核错误串带 "ERR:" 前缀;正文里不再重复。
            if (reason.startsWith("ERR:")) {
                reason = reason.substring(4).trim();
            }
            if (reason.isEmpty()) {
                reason = I18n.t("内核没有返回失败原因(可开调试日志查看 logcat)");
            }

            Paint titlePaint = new Paint(Paint.ANTI_ALIAS_FLAG);
            titlePaint.setColor(Color.parseColor("#ff4d4f"));
            titlePaint.setTextSize(dp(44));
            titlePaint.setFakeBoldText(true);
            titlePaint.setTextAlign(Paint.Align.CENTER);
            titlePaint.setShadowLayer(3f, 1f, 1f, Color.BLACK);

            Paint bodyPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
            bodyPaint.setColor(Color.parseColor("#e8ecf2"));
            bodyPaint.setTextSize(dp(17));
            bodyPaint.setTextAlign(Paint.Align.CENTER);

            Paint hintPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
            hintPaint.setColor(Color.parseColor("#8b93a3"));
            hintPaint.setTextSize(dp(13));
            hintPaint.setTextAlign(Paint.Align.CENTER);

            ArrayList<String> lines = wrapByWidth(I18n.t("原因: %s", reason), bodyPaint, maxWidth);
            if (lines.isEmpty()) {
                lines.add(I18n.t("原因: 未知"));
            }
            // 极长错误不把提示挤出屏幕;多余部分省略。
            if (lines.size() > 8) {
                lines = new ArrayList<>(lines.subList(0, 8));
                lines.add("…");
            }
            float lineHeight = bodyPaint.getTextSize() * 1.5f;
            float gapAfterTitle = dp(22);
            float gapBeforeHint = dp(20);
            float block = titlePaint.getTextSize() + gapAfterTitle
                    + lines.size() * lineHeight + gapBeforeHint + hintPaint.getTextSize();
            float y = Math.max(dp(24), (height - block) / 2f + titlePaint.getTextSize());
            canvas.drawText("ERROR", centerX, y, titlePaint);
            y += gapAfterTitle;
            for (String line : lines) {
                y += lineHeight;
                canvas.drawText(line, centerX, y, bodyPaint);
            }
            y += gapBeforeHint + hintPaint.getTextSize();
            canvas.drawText(I18n.t("返回配置界面检查游戏目录与运行设置"), centerX, y, hintPaint);
        } finally {
            textureView.unlockCanvasAndPost(canvas);
        }
    }

    /** 按像素宽度折行(中文/英文都按字符断,不依赖空格)。 */
    private static ArrayList<String> wrapByWidth(String text, Paint paint, float maxWidth) {
        ArrayList<String> lines = new ArrayList<>();
        for (String paragraph : text.split("\n", -1)) {
            if (paragraph.isEmpty()) {
                lines.add("");
                continue;
            }
            int start = 0;
            while (start < paragraph.length()) {
                int end = paragraph.length();
                while (end > start && paint.measureText(paragraph, start, end) > maxWidth) {
                    end--;
                }
                if (end == start) {
                    // 单个字符就超宽:仍前进一格,避免死循环。
                    end = start + 1;
                }
                lines.add(paragraph.substring(start, end));
                start = end;
            }
        }
        return lines;
    }

    /** 多指时的平均 Y(双指滚动用)。 */
    private float averageY(MotionEvent event) {
        float sum = 0f;
        int n = Math.max(1, event.getPointerCount());
        for (int i = 0; i < event.getPointerCount(); i++) {
            sum += event.getY(i);
        }
        return sum / n;
    }

    /** 一格滚轮(上/下)。 */
    private void enqueueWheel(boolean up) {
        enqueueInput(up ? EV_WHEEL_U : EV_WHEEL_D);
    }

    /** 双击切换模式:触摸 ↔ 虚拟鼠标(仅本次会话;启动值来自配置界面)。 */
    private void toggleMouseMode() {
        mouseMode = !mouseMode;
        // 刻意不写 SharedPreferences:启动值由配置界面决定,游戏内切换
        // 不持久化,避免反过来改掉外部壳的设置。
        if (mouseMode) {
            // 首次进入鼠标模式:光标落在画面中心。
            if (virtualX < 0) {
                virtualX = textureView.getWidth() / 2f;
                virtualY = textureView.getHeight() / 2f;
            }
            pointerX = (int) virtualX;
            pointerY = (int) virtualY;
            pointerDirty = true;
        } else {
            // 退出鼠标模式:把脚本光标移出视口,别留 hover。
            clearCursorAfterRelease = true;
        }
        if (overlayView != null) {
            overlayView.invalidate();
        }
        if (controlPanel != null) {
            controlPanel.invalidate();
        }
    }

    private float panelHiddenTranslationX() {
        // 面板右侧有留白,滑出距离要盖过面板宽度+右边距。
        return dpf(PANEL_WIDTH_DP + PANEL_RIGHT_DP + 8f);
    }

    /** 只显示右上角边缘短条;hideDelayMs<=0 时保持常显(面板开启期间)。 */
    private void showEdgeHint(long hideDelayMs) {
        if (uiHandler != null) {
            uiHandler.removeCallbacks(edgeHintAutoHide);
        }
        edgeHintVisible = true;
        animateEdgeHint(0f);
        if (uiHandler != null && hideDelayMs > 0) {
            uiHandler.postDelayed(edgeHintAutoHide, hideDelayMs);
        }
    }

    /** 边缘短条滑出并隐藏(关闭后延迟触发)。 */
    private void hideEdgeHint() {
        if (uiHandler != null) {
            uiHandler.removeCallbacks(edgeHintAutoHide);
        }
        if (!edgeHintVisible) {
            edgeHintSlide = 1f;
            return;
        }
        animateEdgeHint(1f);
    }

    private void animateEdgeHint(float target) {
        final int gen = ++edgeHintAnimGen;
        if (edgeHintAnimator != null) {
            edgeHintAnimator.cancel();
        }
        if (overlayView == null) {
            edgeHintSlide = target;
            edgeHintVisible = target < 0.5f;
            return;
        }
        edgeHintAnimator = android.animation.ValueAnimator.ofFloat(edgeHintSlide, target);
        edgeHintAnimator.setDuration(260);
        edgeHintAnimator.setInterpolator(
                new android.view.animation.AccelerateDecelerateInterpolator());
        edgeHintAnimator.addUpdateListener(animation -> {
            edgeHintSlide = (float) animation.getAnimatedValue();
            if (overlayView != null) {
                overlayView.invalidate();
            }
        });
        edgeHintAnimator.addListener(new android.animation.AnimatorListenerAdapter() {
            @Override
            public void onAnimationEnd(android.animation.Animator animation) {
                if (gen != edgeHintAnimGen) {
                    return;
                }
                if (target > 0.5f) {
                    edgeHintVisible = false;
                    edgeHintSlide = 1f;
                } else {
                    edgeHintSlide = 0f;
                }
                if (overlayView != null) {
                    overlayView.invalidate();
                }
            }
        });
        edgeHintAnimator.start();
    }

    /** 拉起右上角悬浮控制条(位置固定,始终与自动展示一致)。 */
    private void openPanel() {
        // 手动打开:不自动收起,由用户关闭。
        openPanel(0L);
    }

    private void openPanel(long autoHideMs) {
        if (controlPanel == null || panelOpen) {
            return;
        }
        // 开启状态边缘短条保持常显;手动打开的面板不自动消失。
        showEdgeHint(0);
        panelHideDelayMs = autoHideMs;
        panelOpen = true;
        if (uiHandler != null) {
            uiHandler.removeCallbacks(panelAutoHide);
        }
        controlPanel.animate().cancel();
        controlPanel.setVisibility(View.VISIBLE);
        controlPanel.setTranslationY(0f);
        controlPanel.setTranslationX(panelHiddenTranslationX());
        controlPanel.setAlpha(0.7f);
        controlPanel.setScaleX(0.94f);
        controlPanel.setScaleY(0.94f);
        controlPanel.animate()
                .translationX(0f)
                .alpha(1f)
                .scaleX(1f)
                .scaleY(1f)
                .setDuration(460)
                .setInterpolator(new android.view.animation.OvershootInterpolator(1.8f))
                .start();
        controlPanel.invalidate();
        if (overlayView != null) {
            overlayView.invalidate();
        }
        if (autoHideMs > 0) {
            resetPanelAutoHide(autoHideMs);
        }
    }

    /** 收起悬浮控制条;收起后边缘短条保留一段时间再滑出隐藏。 */
    private void collapsePanel() {
        if (controlPanel == null || !panelOpen) {
            panelOpen = false;
            return;
        }
        panelOpen = false;
        if (uiHandler != null) {
            uiHandler.removeCallbacks(panelAutoHide);
        }
        controlPanel.animate().cancel();
        controlPanel.animate()
                .translationX(panelHiddenTranslationX())
                .alpha(0f)
                .scaleX(0.96f)
                .scaleY(0.96f)
                .setDuration(420)
                .setInterpolator(new android.view.animation.AnticipateOvershootInterpolator(1.1f))
                .withEndAction(() -> {
                    if (!panelOpen && controlPanel != null) {
                        controlPanel.setVisibility(View.GONE);
                        // 关闭后边缘短条继续显示一段时间，再平移动画隐藏。
                        showEdgeHint(EDGE_HINT_AUTO_HIDE_MS);
                    }
                })
                .start();
        controlPanel.invalidate();
        if (overlayView != null) {
            overlayView.invalidate();
        }
    }

    private void resetPanelAutoHide() {
        resetPanelAutoHide(panelHideDelayMs);
    }

    private void resetPanelAutoHide(long holdMs) {
        if (uiHandler == null) {
            return;
        }
        uiHandler.removeCallbacks(panelAutoHide);
        if (panelOpen && holdMs > 0) {
            uiHandler.postDelayed(panelAutoHide, holdMs);
        }
    }

    private void setCtrlHeld(boolean held) {
        if (ctrlHeld == held) {
            return;
        }
        ctrlHeld = held;
        enqueueInput(held ? EV_CTRL_DOWN : EV_CTRL_UP);
        if (controlPanel != null) {
            controlPanel.invalidate();
        }
    }

    private void pulseEsc() {
        enqueueInput(EV_ESC_DOWN);
        enqueueInput(EV_ESC_UP);
    }

    /** 移动虚拟光标(视图坐标,带边界钳制)。 */
    private void moveVirtualCursor(float dx, float dy) {
        float w = Math.max(1, textureView.getWidth());
        float h = Math.max(1, textureView.getHeight());
        virtualX = Math.min(w - 1, Math.max(0, virtualX + dx));
        virtualY = Math.min(h - 1, Math.max(0, virtualY + dy));
        pointerX = (int) virtualX;
        pointerY = (int) virtualY;
        pointerDirty = true;
        if (overlayView != null) {
            overlayView.invalidate();
        }
    }

    /**
     * 最外层容器:统一拦截右侧边框向内滑动,不依赖子 View 是否消费触摸。
     * 面板已打开时不拦截,正常交给面板/画面处理。
     */
    private final class ShellContainer extends FrameLayout {
        private float edgeDownX;
        private float edgeDownY;
        private boolean trackingEdge;

        ShellContainer(Context context) {
            super(context);
        }

        /** 只在右上角边缘短条附近触发，不覆盖整个右边缘。 */
        private boolean inPanelEdgeZone(float x, float y) {
            float left = getWidth() - dpf(PANEL_RIGHT_DP + 16f);
            float top = dpf(PANEL_TOP_DP + 4f);
            float bottom = dpf(PANEL_TOP_DP + 20f + 48f + 16f);
            return x >= left && y >= top && y <= bottom;
        }

        @Override
        public boolean onInterceptTouchEvent(MotionEvent event) {
            switch (event.getActionMasked()) {
                case MotionEvent.ACTION_DOWN:
                    trackingEdge = !panelOpen
                            && inPanelEdgeZone(event.getX(), event.getY());
                    edgeDownX = event.getX();
                    edgeDownY = event.getY();
                    return false;
                case MotionEvent.ACTION_MOVE:
                    if (trackingEdge) {
                        float dx = event.getX() - edgeDownX;
                        float dy = event.getY() - edgeDownY;
                        if (dx < -dpf(PANEL_EDGE_SWIPE_DP)
                                && Math.abs(dx) > Math.abs(dy) * 0.75f) {
                            trackingEdge = false;
                            if (!edgeHintVisible) {
                                // 第一次滑动只显示右上角边缘提示条。
                                showEdgeHint(EDGE_HINT_AUTO_HIDE_MS);
                            } else {
                                // 第二次滑动拉出右上角面板(手动打开不自动收起)。
                                openPanel();
                            }
                            return true;
                        }
                        if (Math.hypot(dx, dy) > touchSlopPx) {
                            trackingEdge = false;
                        }
                    }
                    return false;
                case MotionEvent.ACTION_UP:
                case MotionEvent.ACTION_CANCEL:
                    trackingEdge = false;
                    return false;
                default:
                    return false;
            }
        }

        @Override
        public boolean onTouchEvent(MotionEvent event) {
            int action = event.getActionMasked();
            if (action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_CANCEL) {
                trackingEdge = false;
            }
            return true;
        }
    }

    /** 虚拟鼠标光标与收起后的边缘提示(只画,不吃触摸)。 */
    private final class OverlayView extends View {
        private final android.graphics.Paint fill = new android.graphics.Paint(android.graphics.Paint.ANTI_ALIAS_FLAG);
        private final android.graphics.Paint edge = new android.graphics.Paint(android.graphics.Paint.ANTI_ALIAS_FLAG);
        private final android.graphics.Paint hint = new android.graphics.Paint(android.graphics.Paint.ANTI_ALIAS_FLAG);
        private final android.graphics.Path arrow = new android.graphics.Path();

        OverlayView(Context context) {
            super(context);
            setWillNotDraw(false);
            fill.setStyle(android.graphics.Paint.Style.FILL);
            fill.setColor(Color.WHITE);
            edge.setStyle(android.graphics.Paint.Style.STROKE);
            edge.setStrokeWidth(dpf(1.5f));
            edge.setColor(0xCC000000);
            hint.setStyle(android.graphics.Paint.Style.FILL);
            hint.setColor(0x66FFFFFF);
        }

        @Override
        protected void onDraw(Canvas canvas) {
            // 边缘短条:内缩避开曲面屏边缘,上下位置靠右上但不贴顶,
            // 显隐用水平滑入/滑出平移动画。
            if (edgeHintVisible) {
                float w = dpf(4.5f);
                float h = dpf(48f);
                float slide = edgeHintSlide * dpf(PANEL_RIGHT_DP + 16f);
                float x = getWidth() - dpf(7f) - w + slide;
                float y = dpf(PANEL_TOP_DP + 20f);
                canvas.drawRoundRect(x, y, x + w, y + h, w / 2f, w / 2f, hint);
            }
            if (!mouseMode || virtualX < 0) {
                return;
            }
            float x = virtualX;
            float y = virtualY;
            arrow.reset();
            arrow.moveTo(x, y);
            arrow.lineTo(x, y + dpf(20));
            arrow.lineTo(x + dpf(5.5f), y + dpf(15));
            arrow.lineTo(x + dpf(9), y + dpf(21.5f));
            arrow.lineTo(x + dpf(12.5f), y + dpf(19.5f));
            arrow.lineTo(x + dpf(9), y + dpf(13));
            arrow.lineTo(x + dpf(15), y + dpf(13));
            arrow.close();
            canvas.drawPath(arrow, fill);
            canvas.drawPath(arrow, edge);
        }
    }

    /** 右侧可收起的低透明度控制条:默认隐藏,右边缘向内滑入。 */
    private final class ControlPanel extends View {
        private static final int BUTTONS = 5;
        private static final int BTN_COLLAPSE = 0;
        private static final int BTN_MODE = 1;
        private static final int BTN_HUD = 2;
        private static final int BTN_CTRL = 3;
        private static final int BTN_ESC = 4;
        private final android.graphics.Paint panelPaint = new android.graphics.Paint(android.graphics.Paint.ANTI_ALIAS_FLAG);
        private final android.graphics.Paint strokePaint = new android.graphics.Paint(android.graphics.Paint.ANTI_ALIAS_FLAG);
        private final android.graphics.Paint activePaint = new android.graphics.Paint(android.graphics.Paint.ANTI_ALIAS_FLAG);
        private final android.graphics.Paint iconPaint = new android.graphics.Paint(android.graphics.Paint.ANTI_ALIAS_FLAG);
        private final android.graphics.Paint textPaint = new android.graphics.Paint(android.graphics.Paint.ANTI_ALIAS_FLAG);
        private final android.graphics.Path arrow = new android.graphics.Path();
        private final android.graphics.Path chevron = new android.graphics.Path();
        private final android.graphics.RectF panelRect = new android.graphics.RectF();
        private final android.graphics.RectF rowRect = new android.graphics.RectF();
        private int pressedIndex = -1;
        private float downX, downY;
        private boolean swipeCollapse;

        ControlPanel(Context context) {
            super(context);
            setClickable(true);
            setFocusable(false);
            panelPaint.setStyle(android.graphics.Paint.Style.FILL);
            // 低透明度,只做一层很淡的玻璃底板,不能喧宾夺主。
            panelPaint.setColor(0x59141A22);
            strokePaint.setStyle(android.graphics.Paint.Style.STROKE);
            strokePaint.setStrokeWidth(dpf(1f));
            strokePaint.setColor(0x1FFFFFFF);
            activePaint.setStyle(android.graphics.Paint.Style.FILL);
            iconPaint.setStyle(android.graphics.Paint.Style.FILL);
            iconPaint.setColor(0xA6FFFFFF);
            textPaint.setColor(0xA6FFFFFF);
            textPaint.setTextAlign(android.graphics.Paint.Align.CENTER);
            textPaint.setTextSize(dpf(10f));
        }

        private float pad() {
            return dpf(6f);
        }

        private float gap() {
            return dpf(5f);
        }

        private float buttonHeight(float h) {
            return (h - pad() * 2 - gap() * (BUTTONS - 1)) / BUTTONS;
        }

        private void buttonRect(int index, float w, float h, android.graphics.RectF out) {
            float bh = buttonHeight(h);
            float top = pad() + index * (bh + gap());
            out.set(pad(), top, w - pad(), top + bh);
        }

        private int hitIndex(float x, float y) {
            int w = getWidth();
            int h = getHeight();
            if (w <= 0 || h <= 0) {
                return -1;
            }
            float x0 = pad();
            float x1 = w - pad();
            if (x < x0 || x > x1) {
                return -1;
            }
            float bh = buttonHeight(h);
            for (int i = 0; i < BUTTONS; i++) {
                float top = pad() + i * (bh + gap());
                if (y >= top && y <= top + bh) {
                    return i;
                }
            }
            return -1;
        }

        @Override
        protected void onDraw(Canvas canvas) {
            int w = getWidth();
            int h = getHeight();
            if (w <= 0 || h <= 0) {
                return;
            }
            panelRect.set(0, 0, w, h);
            canvas.drawRoundRect(panelRect, dpf(14), dpf(14), panelPaint);
            canvas.drawRoundRect(panelRect, dpf(14), dpf(14), strokePaint);
            for (int i = 0; i < BUTTONS; i++) {
                buttonRect(i, w, h, rowRect);
                boolean active = (i == BTN_CTRL && ctrlHeld)
                        || (i == BTN_HUD && (showHud || showVersionBadge));
                boolean pressed = (i == pressedIndex);
                if (active || pressed) {
                    activePaint.setColor(active ? 0x2E6BD5FF : 0x1FFFFFFF);
                    canvas.drawRoundRect(rowRect, dpf(10), dpf(10), activePaint);
                }
                float cx = rowRect.centerX();
                float cy = rowRect.centerY();
                switch (i) {
                    case BTN_COLLAPSE:
                        drawChevron(canvas, cx, cy);
                        break;
                    case BTN_MODE:
                        drawModeIcon(canvas, cx, cy, Math.min(rowRect.width(), rowRect.height()));
                        break;
                    case BTN_HUD:
                        drawLabel(canvas, "INFO", cx, cy, active);
                        break;
                    case BTN_CTRL:
                        drawLabel(canvas, "CTRL", cx, cy, active);
                        break;
                    case BTN_ESC:
                        drawLabel(canvas, "ESC", cx, cy, false);
                        break;
                    default:
                        break;
                }
            }
        }

        private void drawChevron(Canvas canvas, float cx, float cy) {
            float s = dpf(4.2f);
            chevron.reset();
            chevron.moveTo(cx - s * 0.35f, cy - s);
            chevron.lineTo(cx + s * 0.55f, cy);
            chevron.lineTo(cx - s * 0.35f, cy + s);
            iconPaint.setStyle(android.graphics.Paint.Style.STROKE);
            iconPaint.setStrokeCap(android.graphics.Paint.Cap.ROUND);
            canvas.drawPath(chevron, iconPaint);
            iconPaint.setStyle(android.graphics.Paint.Style.FILL);
            iconPaint.setStrokeCap(android.graphics.Paint.Cap.BUTT);
        }

        private void drawModeIcon(Canvas canvas, float cx, float cy, float size) {
            iconPaint.setStyle(android.graphics.Paint.Style.FILL);
            if (mouseMode) {
                float s = size * 0.22f;
                arrow.reset();
                arrow.moveTo(cx - s * 0.5f, cy - s);
                arrow.lineTo(cx - s * 0.5f, cy + s * 0.9f);
                arrow.lineTo(cx - s * 0.05f, cy + s * 0.45f);
                arrow.lineTo(cx + s * 0.35f, cy + s * 1.05f);
                arrow.lineTo(cx + s * 0.75f, cy + s * 0.8f);
                arrow.lineTo(cx + s * 0.35f, cy + s * 0.25f);
                arrow.lineTo(cx + s * 0.85f, cy + s * 0.25f);
                arrow.close();
                canvas.drawPath(arrow, iconPaint);
            } else {
                float r = size * 0.16f;
                canvas.drawCircle(cx, cy, r, iconPaint);
                iconPaint.setStyle(android.graphics.Paint.Style.STROKE);
                iconPaint.setStrokeWidth(dpf(1.5f));
                canvas.drawCircle(cx, cy, r * 1.7f, iconPaint);
                iconPaint.setStyle(android.graphics.Paint.Style.FILL);
            }
        }

        private void drawLabel(Canvas canvas, String label, float cx, float cy, boolean active) {
            textPaint.setColor(active ? 0xF2EAF8FF : 0xA6FFFFFF);
            android.graphics.Paint.FontMetrics metrics = textPaint.getFontMetrics();
            float baseline = cy - (metrics.ascent + metrics.descent) / 2f;
            canvas.drawText(label, cx, baseline, textPaint);
        }

        @Override
        public boolean onTouchEvent(MotionEvent event) {
            switch (event.getActionMasked()) {
                case MotionEvent.ACTION_DOWN:
                    downX = event.getX();
                    downY = event.getY();
                    swipeCollapse = false;
                    pressedIndex = hitIndex(downX, downY);
                    resetPanelAutoHide();
                    invalidate();
                    return true;
                case MotionEvent.ACTION_MOVE: {
                    float dx = event.getX() - downX;
                    float dy = event.getY() - downY;
                    if (dx > dpf(18f) && dx > Math.abs(dy) * 1.2f) {
                        swipeCollapse = true;
                        pressedIndex = -1;
                        invalidate();
                        return true;
                    }
                    if (pressedIndex >= 0 && Math.hypot(dx, dy) > touchSlopPx) {
                        pressedIndex = -1;
                        invalidate();
                    }
                    return true;
                }
                case MotionEvent.ACTION_UP: {
                    int index = pressedIndex;
                    pressedIndex = -1;
                    invalidate();
                    if (swipeCollapse) {
                        swipeCollapse = false;
                        collapsePanel();
                        return true;
                    }
                    if (index >= 0 && hitIndex(event.getX(), event.getY()) == index) {
                        activateButton(index);
                    }
                    return true;
                }
                case MotionEvent.ACTION_CANCEL:
                    pressedIndex = -1;
                    swipeCollapse = false;
                    invalidate();
                    return true;
                default:
                    return true;
            }
        }

        private void activateButton(int index) {
            switch (index) {
                case BTN_COLLAPSE:
                    collapsePanel();
                    break;
                case BTN_MODE:
                    toggleMouseMode();
                    resetPanelAutoHide();
                    break;
                case BTN_HUD:
                    toggleHud();
                    resetPanelAutoHide();
                    break;
                case BTN_CTRL:
                    setCtrlHeld(!ctrlHeld);
                    resetPanelAutoHide();
                    break;
                case BTN_ESC:
                    pulseEsc();
                    resetPanelAutoHide();
                    break;
                default:
                    break;
            }
        }
    }

    /** 入队一次输入;队列积压超过上限时丢最旧(防止异常情况下无限增长)。 */
    private void enqueueInput(int kind) {
        // 先计数再入队:渲染线程 poll 成功后才减。并发时计数最多短暂偏大,
        // 不会漏掉任何一条事件;也不再用 O(n) 的 size() 遍历队列。
        if (pendingCount.incrementAndGet() > 512) {
            if (pendingInputs.poll() != null) {
                pendingCount.decrementAndGet();
            }
            inputDropped++;
        }
        pendingInputs.add(new int[]{kind});
    }

    /**
     * GPU 可用性的保守探测。
     *
     * <p>Android 模拟器的 gfxstream Vulkan 实现在 `vkQueueSubmit` 里对空指针
     * 解引用(实测 `vulkan.ranchu.so` SIGSEGV),而 wgpu 的首帧提交必然触发。
     * 这是**进程级崩溃**,Java 无法捕获,所以只能在启动前判定:模拟器环境
     * 一律建议 CPU,真机才放行 GPU。
     */
    private boolean isEmulator() {
        String fingerprint = Build.FINGERPRINT == null ? "" : Build.FINGERPRINT;
        String hardware = Build.HARDWARE == null ? "" : Build.HARDWARE;
        String product = Build.PRODUCT == null ? "" : Build.PRODUCT;
        return fingerprint.contains("generic")
                || fingerprint.contains("emulator")
                || hardware.contains("ranchu")
                || hardware.contains("goldfish")
                || product.contains("sdk")
                || product.contains("emulator");
    }

    /** 返回配置界面并带上原因(壳据此提示)。 */
    private void setResultAndReturn() {
        android.content.Intent result = new android.content.Intent();
        result.putExtra(EXTRA_START_ERROR, statusLine);
        setResult(RESULT_CANCELED, result);
        runOnUiThread(this::finish);
    }

    /**
     * 睡到 `deadlineNanos`。用 `Thread.sleep(ms, ns)` 而不是
     * `SystemClock.sleep(ms)`:后者只有毫秒粒度,60Hz(16.67ms)会被抬到
     * 17~18ms,直接丢掉 3~5 帧/秒。
     */
    private static void sleepUntil(long deadlineNanos) {
        while (true) {
            long remaining = deadlineNanos - System.nanoTime();
            if (remaining <= 0) {
                return;
            }
            long millis = remaining / 1_000_000L;
            int nanos = (int) (remaining % 1_000_000L);
            try {
                if (millis > 0 || nanos > 0) {
                    Thread.sleep(millis, nanos);
                }
            } catch (InterruptedException interrupted) {
                Thread.currentThread().interrupt();
                return;
            }
        }
    }

    /** dp → 像素(浮点版;绘制用,避免取整跳动)。 */
    private float dpf(float value) {
        return value * getResources().getDisplayMetrics().density;
    }

    private int dp(int value) {
        return Math.round(value * getResources().getDisplayMetrics().density);
    }

    private static int clamp(int value, int low, int high) {
        return value < low ? low : Math.min(value, high);
    }
}
