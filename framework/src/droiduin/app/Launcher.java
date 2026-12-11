package droiduin.app;

import android.app.Activity;
import android.app.Application;
import android.content.ComponentName;
import android.content.Intent;
import android.os.Handler;
import android.os.Looper;
import android.util.Log;

import java.io.File;

/**
 * Runs one app in this process: the main thread becomes the main Looper, then the Application
 * and the launcher Activity are created and driven to resumed, and the loop runs until the
 * app's {@link ActivityTask} is empty. There is no ActivityThread or system server: this class
 * and the task are both.
 *
 * <p>Each Launcher instance drives one Activity of the task through its lifecycle: launch,
 * pause, stop, restart and resume, relaunch on configuration changes, restart at a size the
 * user chose ({@link #restartAtNewSize}), destroy, and the new intents and results it gets
 * before resuming. The task decides when.
 *
 * <p>Called by {@code droiduin run} with the arguments {@code <package> <activity-class>
 * <apk-path> <data-dir> <application-class> <theme> <label> <classes-jar> [intent options]}:
 * class names fully qualified, the application class empty when the manifest names none, the
 * theme a style resource id (0 for none), the label {@code @<id>} for a string resource, else
 * literal text (empty for none), and the app's translated classes, which load through an
 * {@link AppClassLoader}. Intent options ({@link #parseIntent}) start the activity their intent
 * resolves to through the manifest's intent filters, else the launcher activity starts with
 * {@code MAIN}/{@code LAUNCHER}.
 *
 * <p>In a process other than the main one ({@link Processes}), or one started for an envelope,
 * the first activities are the envelope's instead.
 *
 * <p>Later {@code droiduin run}s of the same package reach this process through
 * {@link #onLaunch}: their intent starts like {@code startActivity} from outside the app
 * ({@code onNewIntent} for {@code singleTop}/{@code singleTask} activities), and no intent
 * raises the window.
 *
 * <p>The Activity gets a Wayland window ({@link droiduin.display.Window}) unless
 * {@code -Ddroiduin.headless=1} is set or there is no {@code WAYLAND_DISPLAY}; then nothing is
 * shown, until another app with a display starts an activity here (droiduin-system passes a
 * connection to its display with the start, {@link droiduin.display.Window#offerDisplay}),
 * as an Android process shows whatever activity starts in it; frames are drawn only for {@code -Ddroiduin.snapshot=<png>} or the UI explorer
 * ({@code -Ddroiduin.explore}, {@link droiduin.explore.Explorer}), which starts once the first
 * Activity is up.
 */
public final class Launcher {
    private static final String TAG = "Launcher";

    private final AppAccess mAccess;
    private final String mPackageName;
    private final String mApkPath;
    private final File mDataDir;
    private final ClassLoader mLoader;
    private final Looper mMainLooper;
    private final ContextImpl.SharedResources mResources;
    private final Application mApp;
    private final String mActivityClass;
    private final ComponentName mComponent;
    private final int mTheme;
    private final droiduin.display.Window mWindow;
    private final Handler mMain;
    /** {@code android:configChanges}: changes the Activity handles without a relaunch. */
    private final int mConfigChanges;
    /**
     * The system's configuration (settings and window, {@link #systemConfiguration}) the
     * current Activity was created with or last told about. Changes are looked for in it, not
     * in the Resources' configuration: what the app sets there itself (its own locale through
     * {@code Resources.updateConfiguration}) is no system change, so no relaunch, as on Android.
     */
    private final android.content.res.Configuration mConfig =
            new android.content.res.Configuration();
    /** The size thresholds of the app's resources; null until the first change. */
    private SizeConfigurationBuckets mSizeBuckets;
    private Activity mActivity;
    /** The current Activity's own Resources ({@code SharedResources.forActivity}). */
    private android.content.res.Resources mActivityResources;

    private final ActivityTask mTask;
    final android.content.pm.ActivityInfo mInfo;
    private final Intent mIntent;
    /** The record that started this one for a result ({@code mRequestCode}), or null. */
    final Launcher mResultTo;
    final int mRequestCode;
    /** Started for another app's {@code startActivityForResult}: the broker's result id. */
    long mRemoteResult;
    /** Where this activity's result goes instead ({@link ActivityTask#startForCallback}). */
    java.util.function.BiConsumer<Integer, Intent> mResultCallback;
    /** The package of the other app {@link #mRemoteResult} answers. */
    String mRemoteCaller;
    /** Lifecycle state: one of the {@code STATE_*} below. */
    private int mState = STATE_NEW;
    /** {@code recreate()} or a configuration change while not resumed: relaunch on resume. */
    private boolean mRelaunchOnResume;
    /** The relaunch on resume is a restart at a new size ({@link #restartAtNewSize}). */
    private boolean mRestartOnResume;
    /** {@code Activity.setTranslucent}'s choice, else null for the theme's. */
    Boolean mTranslucent;
    /** The record's token, the same across relaunches ({@link TaskLayout#getToken}). */
    android.os.IBinder mToken = new android.os.Binder();
    /** Where the Activity's window is in the task window ({@link TaskLayout}); null fills it. */
    private android.graphics.Rect mBounds;
    /** Delivered just before the Activity next resumes: new intents, then results. */
    private final java.util.ArrayList<Intent> mNewIntents = new java.util.ArrayList<>();
    private final java.util.ArrayList<Result> mResults = new java.util.ArrayList<>();

    /** A result for {@code onActivityResult}, or {@code run}'s own delivery when set. */
    private record Result(int requestCode, int resultCode, Intent data, Runnable run) {}

    /** The launch option of a start in the background ({@code droiduin run --background}). */
    private static final String BACKGROUND = "--background";
    /**
     * The launch option of {@code droiduin calendar|contacts|call-log move} ({@code droiduin
     * run --store-move <group> private|shared}): the app's data of that permission group moves
     * between its stores ({@link PrivateStores}), then the process ends.
     */
    private static final String STORE_MOVE = "--store-move";

    /** What a later task needs (the process's first one may end; see {@link #openTask}). */
    private record AppState(AppAccess access, String packageName, String apkPath, File dataDir,
            ClassLoader loader, Looper mainLooper, ContextImpl.SharedResources resources,
            Application app, ApplicationPackageManager pm, String activityClass, int theme,
            String label) {}

    private static AppState sState;

    /** Later launches ({@link #onLaunch}): queued until the task runs; guarded by the class. */
    private static java.util.ArrayList<String[]> sLaunches = new java.util.ArrayList<>();
    private static Handler sLaunchHandler;
    private static ActivityTask sLaunchTask;
    private static String sLaunchPackage;

    /** Not created yet (a lower {@code startActivities} intent). */
    private static final int STATE_NEW = 0;
    /** Created, then finished before it resumed. */
    private static final int STATE_CREATED = 1;
    private static final int STATE_RESUMED = 2;
    private static final int STATE_PAUSED = 3;
    private static final int STATE_STOPPED = 4;
    private static final int STATE_DESTROYED = 5;

    private Launcher(AppAccess access, String packageName, String apkPath, File dataDir,
            ClassLoader loader, Looper mainLooper, ContextImpl.SharedResources resources,
            Application app, droiduin.display.Window window, ActivityTask task,
            android.content.pm.ActivityInfo info, Intent intent, Launcher resultTo,
            int requestCode) {
        mAccess = access;
        mPackageName = packageName;
        mApkPath = apkPath;
        mDataDir = dataDir;
        mLoader = loader;
        mMainLooper = mainLooper;
        mResources = resources;
        mApp = app;
        mActivityClass = info.targetActivity != null ? info.targetActivity : info.name;
        mComponent = new ComponentName(packageName, info.name);
        mTheme = info.getThemeResource();
        mWindow = window;
        mMain = new Handler(mainLooper);
        mConfigChanges = info.configChanges;
        mTask = task;
        mInfo = info;
        mIntent = intent;
        mResultTo = resultTo;
        mRequestCode = requestCode;
    }

    /** A record for another Activity of the same app and task. */
    Launcher create(android.content.pm.ActivityInfo info, Intent intent, Launcher resultTo,
            int requestCode) {
        return new Launcher(mAccess, mPackageName, mApkPath, mDataDir, mLoader, mMainLooper,
                mResources, mApp, mWindow, mTask, info, intent, resultTo, requestCode);
    }

    Activity activity() {
        return mActivity;
    }

    /** The intent this record's Activity was started with (a task's root intent, at its root). */
    Intent rootIntent() {
        return mIntent;
    }

    /** Whether the Activity runs (created, not destroyed) and has not finished. */
    boolean isActive() {
        return mActivity != null && mState != STATE_DESTROYED && !mActivity.isFinishing();
    }

    boolean isResumed() {
        return mState == STATE_RESUMED;
    }

    /** Whether the Activity is gone as soon as another one covers it. */
    boolean isNoHistory() {
        return (mInfo.flags & android.content.pm.ActivityInfo.FLAG_NO_HISTORY) != 0
                || (mIntent.getFlags() & Intent.FLAG_ACTIVITY_NO_HISTORY) != 0;
    }

    /**
     * Whether the Activity below shows through this one's window (AOSP
     * {@code isTranslucentOrFloating}: a {@code windowIsTranslucent} or {@code windowIsFloating}
     * theme, or {@code setTranslucent}). False until it is created.
     */
    boolean isTranslucent() {
        if (mActivity == null || mState == STATE_DESTROYED) {
            return false;
        }
        if (mTranslucent != null) {
            return mTranslucent;
        }
        android.content.res.TypedArray a = mActivity.getTheme().obtainStyledAttributes(
                new int[] {android.R.attr.windowIsTranslucent, android.R.attr.windowIsFloating});
        boolean translucent = a.getBoolean(0, false) || a.getBoolean(1, false);
        a.recycle();
        return translucent;
    }

    /** The root the Activity's window is drawn in, or null while it has none. */
    droiduin.view.ViewRoot root() {
        if (mActivity == null) {
            return null;
        }
        android.view.View decor = mActivity.getWindow().peekDecorView();
        return decor != null && decor.getParent() instanceof droiduin.view.ViewRoot root
                ? root : null;
    }

    /** The Activity's own bounds in the task window, or null when it fills it. */
    android.graphics.Rect bounds() {
        return mBounds;
    }

    /** The Activity's bounds in the task window {@code task}: its own, else the task's. */
    android.graphics.Rect boundsIn(android.graphics.Rect task) {
        return mBounds != null ? mBounds : task;
    }

    /**
     * Gives the Activity {@code bounds} in the task window (null fills it): its window moves
     * there and, if {@code notify}, a created Activity hears of its new configuration.
     * Whether they changed.
     */
    boolean setBounds(android.graphics.Rect bounds, boolean notify) {
        if (java.util.Objects.equals(bounds, mBounds)) {
            return false;
        }
        mBounds = bounds != null ? new android.graphics.Rect(bounds) : null;
        droiduin.view.ViewRoot root = root();
        if (root != null) {
            root.setEmbeddedBounds(mBounds);
        }
        if (notify && mActivity != null && mState != STATE_NEW && mState != STATE_DESTROYED) {
            onConfigurationChanged(0);
        }
        return true;
    }

    /** The app's window metrics (the task window's). */
    android.util.DisplayMetrics appMetrics() {
        return mResources.get().getDisplayMetrics();
    }

    /**
     * The metrics of the Activity's window: the task window's, at its own bounds' size when
     * it has bounds (AOSP {@code TaskFragment.computeConfigResourceOverrides}).
     */
    private android.util.DisplayMetrics windowMetrics() {
        android.util.DisplayMetrics app = appMetrics();
        if (mBounds == null) {
            return app;
        }
        android.util.DisplayMetrics m = new android.util.DisplayMetrics();
        m.setTo(app);
        m.widthPixels = mBounds.width();
        m.heightPixels = mBounds.height();
        return m;
    }

    /** Queues an intent for {@code onNewIntent} before the Activity next resumes. */
    void addNewIntent(Intent intent) {
        mNewIntents.add(intent);
    }

    /** Queues a result for {@code onActivityResult} before the Activity next resumes. */
    void addResult(int requestCode, int resultCode, Intent data) {
        mResults.add(new Result(requestCode, resultCode, data, null));
    }

    /**
     * Queues {@code run}, a result delivered otherwise than {@code onActivityResult}
     * ({@code onRequestPermissionsResult}), in the results' place before the Activity next
     * resumes.
     */
    void addResult(Runnable run) {
        mResults.add(new Result(0, 0, null, run));
    }

    /** {@code onPause}, if resumed. */
    void pause() {
        if (mState == STATE_RESUMED) {
            mAccess.performPause(mActivity);
            mState = STATE_PAUSED;
        }
    }

    /** {@code onStop} (and the state save), if paused. */
    void stop() {
        if (mState == STATE_PAUSED) {
            mAccess.performStop(mActivity);
            mState = STATE_STOPPED;
        }
    }

    /**
     * {@code onRestart}/{@code onStart}, if stopped: the Activity is visible again, paused,
     * under a translucent one.
     */
    void restart() {
        if (mState == STATE_STOPPED) {
            if (relaunchIfPending()) {
                pause();
                return;
            }
            mAccess.performRestart(mActivity);
            mState = STATE_PAUSED;
        }
    }

    /**
     * Resumes an Activity shown beside the top (Activity Embedding), restarting it first if
     * stopped; the window and its shape stay the top's. Nothing for one never created.
     */
    void resumeBeside() {
        if (mActivity == null || mState == STATE_RESUMED || mState == STATE_DESTROYED
                || mActivity.isFinishing()) {
            return;
        }
        if (relaunchIfPending()) {
            return;
        }
        if (mState == STATE_STOPPED) {
            Activity before = mActivity;
            onConfigurationChanged(0);
            if (mActivity != before) {
                return; // relaunched, now resumed
            }
            mAccess.performRestart(mActivity);
            mState = STATE_PAUSED;
        }
        if (mState == STATE_PAUSED) {
            deliverPending();
            mAccess.performResume(mActivity);
            mState = STATE_RESUMED;
        }
    }

    /** Whatever of {@code onPause}, {@code onStop} and {@code onDestroy} is still due. */
    void destroy() {
        if (mActivity != null && mState != STATE_DESTROYED) {
            mAccess.setFinishing(mActivity);
            mAccess.performTeardown(mActivity);
        }
        mState = STATE_DESTROYED;
    }

    /**
     * Brings the Activity to resumed and into the window: creates it if it was never
     * created, relaunches it if {@code recreate()} or a configuration change asked for that
     * while it was in the background, else restarts a stopped one; then it gets its queued
     * new intents and results, and resumes.
     */
    void resume() {
        if (mActivity == null) {
            mRelaunchOnResume = false;
            mRestartOnResume = false;
            launchOrThrow();
            return;
        }
        if (relaunchIfPending()) {
            return;
        }
        // Back on top (the one above finished): the window takes this Activity's shape again.
        applyShape(false);
        if (mState == STATE_STOPPED) {
            Activity before = mActivity;
            onConfigurationChanged(0);
            if (mActivity != before) {
                return; // relaunched, now resumed
            }
            mAccess.performRestart(mActivity);
            mState = STATE_PAUSED;
        }
        if (mState == STATE_PAUSED) {
            deliverPending();
            mAccess.performResume(mActivity);
            mState = STATE_RESUMED;
            show();
        }
    }

    /**
     * The relaunch {@code recreate()}, a configuration change or a restart asked for while
     * the Activity was in the background, done now; whether it was due (the Activity is then
     * resumed).
     */
    private boolean relaunchIfPending() {
        if (!mRelaunchOnResume) {
            return false;
        }
        boolean restart = mRestartOnResume;
        mRelaunchOnResume = false;
        mRestartOnResume = false;
        relaunch(0, restart);
        return true;
    }

    /**
     * The user chose another size for the window, which it has now: the Activity restarts at
     * it, destroyed with its saved state and created again with it (no
     * {@code onConfigurationChanged}, nothing retained: as AOSP's
     * {@code ActivityRecord.restartProcessIfVisible}, whose process restart keeps only the
     * saved state). A {@code shown} one restarts now, back in its state (resumed, or paused
     * under a translucent one); the others when they come back, as AOSP relaunches a
     * background Activity when it is shown again.
     */
    void restartAtNewSize(boolean shown) {
        if (mActivity == null || mActivity.isFinishing() || mState == STATE_NEW
                || mState == STATE_CREATED || mState == STATE_DESTROYED) {
            return;
        }
        if (shown && (mState == STATE_RESUMED || mState == STATE_PAUSED)) {
            boolean paused = mState == STATE_PAUSED;
            mRelaunchOnResume = false;
            mRestartOnResume = false;
            relaunch(0, true);
            if (paused) {
                pause();
            }
        } else {
            mRelaunchOnResume = true;
            mRestartOnResume = true;
        }
    }

    /**
     * Tells the window the shape this Activity asks for (its requested orientation, else the
     * manifest's, its aspect ratio limits and resizeability), which may lock the window's
     * shape. {@code now}: before the Activity is created, so it starts at the new size.
     */
    void applyShape(boolean now) {
        if (mWindow == null) {
            return;
        }
        int orientation = mActivity != null ? mActivity.getRequestedOrientation()
                : mInfo.screenOrientation;
        mWindow.setShape(orientation, mInfo.minAspectRatio, mInfo.maxAspectRatio,
                mInfo.resizeable, now);
    }

    /** Creates the Activity and drives it to resumed: {@link #launch} for a new record. */
    void launchOrThrow() {
        try {
            launch(null, null);
        } catch (ReflectiveOperationException e) {
            throw new RuntimeException("Cannot instantiate activity " + mActivityClass, e);
        }
    }

    private void deliverPending() {
        Activity activity = mActivity;
        while (!mNewIntents.isEmpty()) {
            mAccess.performNewIntent(activity, mNewIntents.remove(0));
        }
        while (!mResults.isEmpty()) {
            Result r = mResults.remove(0);
            if (r.run() != null) {
                r.run().run();
            } else {
                mAccess.performActivityResult(activity, r.requestCode(), r.resultCode(),
                        r.data());
            }
        }
    }

    /**
     * Makes the resumed Activity's decor the window's content. An Activity that is not visible
     * yet ({@code setVisible(false)}, a {@code windowNoDisplay} theme) gets it once it adds its
     * window ({@code setVisible(true)}).
     */
    private void show() {
        if (mWindow == null) {
            return;
        }
        // Activity.performResume attached the decor to its window root.
        android.view.View decor = mActivity.getWindow().peekDecorView();
        if (decor != null && decor.getParent() instanceof droiduin.view.ViewRoot root) {
            attach(root);
            return;
        }
        if (mActivity.isFinishing()) {
            return;
        }
        final Activity activity = mActivity;
        activity.getWindow().getDecorView().addOnAttachStateChangeListener(
                new android.view.View.OnAttachStateChangeListener() {
                    @Override
                    public void onViewAttachedToWindow(android.view.View v) {
                        v.removeOnAttachStateChangeListener(this);
                        if (mActivity == activity && mWindow != null
                                && v.getParent() instanceof droiduin.view.ViewRoot root) {
                            attach(root);
                        }
                    }

                    @Override
                    public void onViewDetachedFromWindow(android.view.View v) {
                    }
                });
    }

    /**
     * Makes {@code root} the window's content when this is the task's top (an Activity
     * relaunched beside the top is drawn under it instead), in its bounds.
     */
    private void attach(droiduin.view.ViewRoot root) {
        root.setEmbeddedBounds(mBounds);
        if (mTask.isTop(this)) {
            mWindow.attach(root, mTask.closeRequest());
        }
        mTask.restack();
    }

    /**
     * A setting in the configuration changed (night mode, font scale, locales), or the system
     * palette did ({@code assets}): rebuild the Resources' configuration for the current
     * metrics and pass the change on like a window's.
     */
    void applySettings(boolean assets) {
        android.content.res.Resources res = mResources.get();
        android.content.res.Configuration system =
                droiduin.res.AppResources.configuration(res.getDisplayMetrics());
        res.updateConfiguration(system, null);
        // AOSP ResourcesManager.applyConfigurationToResources: the system's too.
        android.content.res.Resources.updateSystemConfiguration(system, res.getDisplayMetrics());
        onConfigurationChanged(assets ? android.content.pm.ActivityInfo.CONFIG_ASSETS_PATHS : 0);
    }

    /**
     * Creates the Activity and drives it to resumed, restoring {@code state} and handing it
     * {@code retained} ({@code getLastNonConfigurationInstance}) when relaunching.
     */
    private void launch(android.os.Bundle state, Object retained)
            throws ReflectiveOperationException {
        if (state == null) {
            applyShape(true);
        }
        ContextImpl activityContext = new ContextImpl(mPackageName, mApkPath, mDataDir, mLoader,
                mMainLooper, mResources);
        mActivityResources = mResources.forActivity();
        if (mBounds != null) {
            // An embedded Activity's Resources have its window's size from the start.
            mActivityResources.updateConfiguration(activityConfiguration(mResources.get()),
                    windowMetrics());
        }
        activityContext.setActivityContext(mActivityResources);
        activityContext.setApplication(mApp);
        Intent intent = mIntent;
        final Activity activity = AppFactory.activity(mLoader, mActivityClass, intent);
        mActivity = activity;
        activityContext.setOuterContext(activity);
        mConfig.setTo(systemConfiguration());
        // finish() only requests the teardown; the task runs it from the loop, after the
        // caller returns. Inner classes, not lambdas: bootstrapping capturing lambdas costs
        // milliseconds at startup.
        final Runnable finish = new Runnable() {
            @Override
            public void run() {
                if (mActivity == activity) {
                    mTask.finish(Launcher.this);
                }
            }
        };
        Runnable finishRequest = new Runnable() {
            @Override
            public void run() {
                mMain.post(finish);
            }
        };
        Runnable recreateRequest = new Runnable() {
            @Override
            public void run() {
                mMain.post(new Runnable() {
                    @Override
                    public void run() {
                        if (mActivity == activity && !activity.isFinishing()) {
                            if (mState == STATE_RESUMED) {
                                relaunch(0, false);
                            } else {
                                mRelaunchOnResume = true;
                            }
                        }
                    }
                });
            }
        };

        mAccess.attachActivity(activity, activityContext, mApp, intent, mComponent,
                finishRequest);
        mAccess.setRelaunchState(activity, recreateRequest, retained);
        // Started for another app's result: that app (the broker names it; Android gives the
        // caller's activity, whose class the broker doesn't know).
        mAccess.setCallingActivity(activity, mResultTo != null ? mResultTo.mComponent
                : mRemoteResult != 0 && mRemoteCaller != null
                        ? new ComponentName(mRemoteCaller, "") : null);
        if (mTheme != 0) {
            activity.setTheme(mTheme);
        }
        mState = STATE_CREATED;
        mAccess.performCreate(activity, state);
        if (!activity.isFinishing()) {
            mAccess.performStart(activity);
        }
        if (activity.isFinishing()) {
            return;
        }
        if (state != null) {
            mAccess.performRestoreInstanceState(activity, state);
        }
        mAccess.performPostCreate(activity, state);
        deliverPending();
        mAccess.performResume(activity);
        mState = STATE_RESUMED;
        show();
    }

    /**
     * The configuration changed (its Resources already updated), plus {@code extra} changes
     * it does not show ({@code CONFIG_ASSETS_PATHS}). As on Android, size changes (screen size,
     * smallest screen size, screen layout) count only when they cross a threshold of the app's
     * resource qualifiers ({@link SizeConfigurationBuckets}); a change the manifest's
     * {@code configChanges} handles goes to {@code onConfigurationChanged}; an unhandled
     * density, night mode, font scale, locale, assets or counted size change relaunches the
     * Activity, and so does an orientation change once the app has used resources with
     * orientation alternatives (a {@code layout-land}). Other unhandled changes (orientation
     * alone, sizes within a bucket) only relayout, unlike Android, which would relaunch for an
     * orientation change too.
     */
    void onConfigurationChanged(int extra) {
        Activity activity = mActivity;
        if (activity == null || activity.isFinishing()) {
            return;
        }
        android.content.res.Configuration system = systemConfiguration();
        int diff = mConfig.diff(system) | extra;
        android.content.res.Resources app = mResources.get();
        if (diff == 0) {
            mActivityResources.updateConfiguration(null, windowMetrics());
            return;
        }
        android.content.res.AssetManager assets = mActivityResources.getAssets();
        if (mSizeBuckets == null) {
            mSizeBuckets = new SizeConfigurationBuckets(assets.getSizeConfigurations());
        }
        int changes = SizeConfigurationBuckets.filterDiff(diff, mConfig, system, mSizeBuckets);
        int relaunchFor = android.content.pm.ActivityInfo.CONFIG_DENSITY
                | android.content.pm.ActivityInfo.CONFIG_UI_MODE
                | android.content.pm.ActivityInfo.CONFIG_FONT_SCALE
                | android.content.pm.ActivityInfo.CONFIG_LOCALE
                | android.content.pm.ActivityInfo.CONFIG_LAYOUT_DIRECTION
                | android.content.pm.ActivityInfo.CONFIG_ASSETS_PATHS
                | android.content.pm.ActivityInfo.CONFIG_SCREEN_SIZE
                | android.content.pm.ActivityInfo.CONFIG_SMALLEST_SCREEN_SIZE
                | android.content.pm.ActivityInfo.CONFIG_SCREEN_LAYOUT;
        if ((assets.getUsedChangingConfigurations()
                & android.content.pm.ActivityInfo.CONFIG_ORIENTATION) != 0) {
            relaunchFor |= android.content.pm.ActivityInfo.CONFIG_ORIENTATION;
        }
        if ((changes & relaunchFor & ~mConfigChanges) != 0) {
            relaunch(changes, false);
            return;
        }
        mConfig.setTo(system);
        // As AOSP's ResourcesManager.updateResourcesForActivity: the Activity's Resources take
        // the new configuration; what the app had changed in them goes.
        mActivityResources.updateConfiguration(activityConfiguration(app), windowMetrics());
        // AOSP ActivityThread.shouldReportChange: the counted changes, or all of them when
        // none counts.
        if (((changes != 0 ? changes : diff) & ~mConfigChanges) == 0) {
            mAccess.performConfigurationChanged(activity, new android.content.res.Configuration(
                    mActivityResources.getConfiguration()));
        }
    }

    /** The configuration the system gives the window now: settings and window metrics. */
    private android.content.res.Configuration systemConfiguration() {
        return droiduin.res.AppResources.configuration(windowMetrics());
    }

    /** The app's configuration with the window fields of the Activity's own bounds. */
    private android.content.res.Configuration activityConfiguration(
            android.content.res.Resources app) {
        return mBounds == null ? app.getConfiguration()
                : droiduin.res.AppResources.windowConfiguration(app.getConfiguration(),
                        windowMetrics());
    }

    /**
     * Saves, destroys and recreates the Activity in the same window (AOSP relaunch), or for a
     * {@code restart} ({@link #restartAtNewSize}) keeps only its saved state: no configuration
     * change, nothing retained, as across AOSP's process restart.
     */
    private void relaunch(int changes, boolean restart) {
        Activity old = mActivity;
        android.os.Bundle state;
        Object retained;
        if (restart) {
            Log.i(TAG, "Restarting " + mComponent.flattenToShortString()
                    + " at the window's new size");
            Processes.restarting(true);
        } else {
            Log.i(TAG, "Relaunching " + mComponent.flattenToShortString()
                    + " for config changes 0x" + Integer.toHexString(changes));
        }
        try {
            if (restart) {
                state = mAccess.performStopForRestart(old);
                mAccess.performTeardown(old);
                retained = null;
            } else {
                state = mAccess.performStopForRelaunch(old, changes);
                retained = mAccess.performDestroyForRelaunch(old);
            }
            launch(state, retained);
        } catch (ReflectiveOperationException e) {
            throw new RuntimeException("Cannot relaunch " + mActivityClass, e);
        } finally {
            Processes.restarting(false);
        }
    }

    /**
     * The log ({@code Log}, {@code System.err}): a copy of stderr made before app code runs.
     * On Android the log is logd's, and apps may point descriptors 1 and 2 elsewhere; gomobile
     * pipes them into goroutines that log each line, which would otherwise read their own
     * output back. Native logging keeps its own copy (crates/droiduin/src/ndk/shim/log.rs).
     */
    private static java.io.PrintStream logStream() {
        try {
            java.io.FileDescriptor copy = android.system.Os.dup(java.io.FileDescriptor.err);
            android.system.Os.fcntlInt(copy, android.system.OsConstants.F_SETFD,
                    android.system.OsConstants.FD_CLOEXEC);
            return new java.io.PrintStream(new java.io.BufferedOutputStream(
                    new java.io.FileOutputStream(copy), 8192), true, System.err.charset());
        } catch (android.system.ErrnoException e) {
            return System.err;
        }
    }

    public static void main(String[] args)
            throws ReflectiveOperationException, java.io.IOException {
        if (args.length < 8) {
            throw new IllegalArgumentException("usage: Launcher <package> <activity> <apk> "
                    + "<data-dir> <application-class|''> <theme> <label> <classes-jar> "
                    + "[intent options]");
        }
        final long start = System.nanoTime();
        final String packageName = args[0];
        System.setErr(logStream());
        android.os.Process.setProcessName(Processes.init(packageName));
        VmProperties.install();
        droiduin.runtime.NativeStats.start();
        Thread.setDefaultUncaughtExceptionHandler(new KillApplicationHandler());
        try {
            start(args, start);
            // The task ended: the process goes as Android ends an idle app's process.
            droiduin.runtime.NativeLoader.ending();
            Processes.end(0);
        } catch (Throwable t) {
            // As on Android, the main thread's uncaught exceptions go through its handler
            // (the app's, or ours by default); it returns only when an app handler swallowed it.
            final Thread main = Thread.currentThread();
            final Thread.UncaughtExceptionHandler handler = main.getUncaughtExceptionHandler();
            // Without a handler of its own, the thread's group hands over to the default one.
            final Thread.UncaughtExceptionHandler effective = handler instanceof ThreadGroup
                    ? Thread.getDefaultUncaughtExceptionHandler() : handler;
            droiduin.explore.Explorer.crashed(t);
            if (!(effective instanceof KillApplicationHandler)) {
                // App crash handlers often exit without logging: keep the cause visible.
                Log.w("droiduin", "uncaught exception on the main thread, handed to "
                        + (effective == null ? "no handler" : effective.getClass().getName()), t);
            }
            handler.uncaughtException(main, t);
            if (AppThread.endedIdle()) {
                // The app's handler ran the main looper itself, and the process then ended
                // idle (AppThread): it ends as that looper's normal end does above.
                droiduin.runtime.NativeLoader.ending();
                Processes.end(0);
            }
            throw t;
        }
    }

    /**
     * AOSP {@code RuntimeInit.KillApplicationHandler} with its {@code LoggingHandler}: logs
     * {@code FATAL EXCEPTION: <thread>} and the trace under {@code AndroidRuntime}, then ends
     * the process with exit code 10, without shutdown hooks. Installed as the default handler
     * before any app code runs, so apps that wrap
     * {@link Thread#getDefaultUncaughtExceptionHandler()} chain to it.
     */
    private static final class KillApplicationHandler implements Thread.UncaughtExceptionHandler {
        private volatile boolean mCrashing;

        @Override
        public void uncaughtException(Thread t, Throwable e) {
            try {
                if (mCrashing) {
                    return;
                }
                mCrashing = true;
                droiduin.explore.Explorer.crashed(e);
                Log.e("AndroidRuntime", "FATAL EXCEPTION: " + t.getName() + "\nProcess: "
                        + android.os.Process.myProcessName() + ", PID: "
                        + android.os.Process.myPid(), e);
                // As ActivityManager.handleApplicationCrash: droiduin-system counts the
                // process's death as a crash.
                if (android.os.ServiceManager.isConnected()) {
                    AmClient.post(AmClient.APP_CRASHED, android.os.Parcel.obtain());
                }
            } catch (Throwable t2) {
                // Logging must not stop the process from ending.
            } finally {
                // Android kills the process here (Process.killProcess, then System.exit):
                // no shutdown hooks or native exit handlers run after a crash.
                Processes.end(10);
                Runtime.getRuntime().halt(10);
            }
        }
    }

    /**
     * Initializes JDK caches apps hit while creating their first activity, on a background
     * thread, so the main thread does not run that interpreted JDK code: the default locale's
     * CLDR data (number and date symbols, calendar data, the time zone; 5-30 ms at the first
     * format) and the security providers behind {@code UUID.randomUUID()} (~10 ms; every
     * androidx {@code Fragment} takes a UUID). Only JDK caches fill, so results are unchanged.
     */
    private static void warmJdkCaches() {
        Thread t = new Thread(() -> {
            java.util.Calendar.getInstance();
            java.text.DecimalFormatSymbols.getInstance();
            java.text.NumberFormat.getInstance();
            java.text.DateFormatSymbols.getInstance();
            java.util.UUID.randomUUID();
        }, "JdkWarmup");
        t.setDaemon(true);
        t.setPriority(Thread.MIN_PRIORITY);
        t.start();
    }

    /**
     * Lists Droiduin's security providers in the JDK's ({@code META-INF/droiduin/java.security},
     * read when the JDK's security framework initializes), where a lookup finds them however
     * far the JDK has got making its providers, then has a thread of its own make them all.
     * Registering them with {@code Security.addProvider} instead needed the JDK's whole
     * provider list made first (SUN, SunEC, SunJCE, SunJSSE and the others; 13-16 ms
     * interpreted), so the main thread waited for that thread before any app code ran: 7-12 ms
     * on every launch (calc, Markor; release, AOT cache). Now nothing waits for it, and an app
     * that uses crypto while it runs waits only for the provider being made. Before anything
     * initializes the JDK's security framework. The default key store type is Android's (BKS),
     * so the JDK's own trust store (its cacerts file) is named PKCS12, which it is.
     */
    private static void listSecurityProviders(File dataDir) {
        System.setProperty("java.security.properties",
                Launcher.class.getResource("/META-INF/droiduin/java.security").toString());
        if (System.getProperty("javax.net.ssl.trustStoreType") == null) {
            System.setProperty("javax.net.ssl.trustStoreType", "PKCS12");
        }
        droiduin.security.KeystoreProvider.init(dataDir);
        Thread t = new Thread(java.security.Security::getProviders, "SecurityInit");
        t.setDaemon(true);
        t.start();
    }

    /**
     * AOSP {@code ActivityThread.initZipPathValidatorCallback}, before the application is made:
     * apps targeting Android 14 or later get the callback that refuses zip entry names that
     * start with "/" or have a ".." element; older ones the default, which accepts all.
     */
    private static void initZipPathValidatorCallback(int targetSdkVersion) {
        if (targetSdkVersion >= android.os.Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            dalvik.system.ZipPathValidator.setCallback(
                    new com.android.internal.os.SafeZipPathValidatorCallback());
        } else {
            dalvik.system.ZipPathValidator.clearCallback();
        }
    }

    /**
     * Moves the app's data of permission group {@code group} to its private store
     * ({@code private}) or the shared one ({@code shared}), printing what moved; a failure ends
     * the process with status 1.
     */
    private static void moveStore(android.content.Context context, String group, String to) {
        try {
            System.out.println(PrivateStores.move(context, group, "private".equals(to)));
        } catch (RuntimeException e) {
            Log.e(TAG, "Moving the app's " + group + " failed", e);
            System.out.println("Moving the app's " + group + " failed: " + e.getMessage());
            Processes.end(1);
        }
    }

    private static void start(String[] args, long start)
            throws ReflectiveOperationException, java.io.IOException {
        final String packageName = args[0];
        final String activityClass = args[1];
        final String apkPath = args[2];
        // args[3] is <prefix>/data/data/<package> on the host; the app is told the path it
        // sees (/data/user/0/<package> where the launcher mapped Android's paths).
        android.os.Environment.setDataDirectory(new File(args[3]).getAbsoluteFile()
                .getParentFile().getParentFile(), packageName);
        final File dataDir = android.os.Environment.appDataDirectory(packageName);
        listSecurityProviders(dataDir);
        final String applicationClass = args[4].isEmpty() ? null : args[4];
        final int theme = Integer.decode(args[5]);
        final String label = args[6];

        // The main looper must be quittable so the process can end when the last Activity
        // finishes; prepareMainLooper() would forbid that.
        Looper.prepare();
        Looper.setMainLooperForTest(Looper.myLooper());
        final Looper mainLooper = Looper.myLooper();
        final AppAccess access = AppAccess.get();
        final ClassLoader ownLoader = new AppClassLoader(packageName, new File(args[7]),
                new File(apkPath), Launcher.class.getClassLoader());
        Thread.currentThread().setContextClassLoader(ownLoader);

        droiduin.settings.SystemSettings.init(packageName, dataDir);
        android.net.ConnectivityManager.initProxy();
        warmJdkCaches();
        final boolean headless = "1".equals(System.getProperty("droiduin.headless"))
                || System.getenv("WAYLAND_DISPLAY") == null;
        // Started for droiduin-system (by it, or by the main process it asked, with an
        // envelope): no window until an activity starts.
        final int startKind = Processes.startKind();
        final boolean background = startKind == Processes.ATTACH
                || startKind == 0 && args.length > 8 && BACKGROUND.equals(args[8]);
        final ContextImpl.SharedResources resources = new ContextImpl.SharedResources(apkPath,
                System.getProperty("droiduin.framework_res"), defaultMetrics(headless));
        Permissions.init(packageName, resources::requestedPermissions);
        // Records the declared permission groups for the hub once startup work is done.
        new android.os.Handler(mainLooper).post(resources::requestedPermissions);
        android.content.res.Resources.setSystemLoader(
                new java.util.function.Supplier<android.content.res.Resources>() {
                    @Override
                    public android.content.res.Resources get() {
                        return resources.loadSystem();
                    }
                });
        if (args.length > 10 && STORE_MOVE.equals(args[8])) {
            // Before the app's class loader is made: none of its code runs.
            moveStore(new ContextImpl(packageName, apkPath, dataDir, ownLoader, mainLooper,
                    resources), args[9], args[10]);
            return;
        }
        // The window comes first: its configure sets the density that inflation uses.
        droiduin.display.Window window = headless || background ? null
                : droiduin.display.Window.open(title(label, packageName, resources),
                        packageName, resources.get(), theme,
                        () -> resources.applicationInfo(packageName, dataDir).icon, null);
        if (window == null && !background) {
            window = droiduin.display.Window.headless(resources.get());
        }
        // AOSP LoadedApk: the app's component factory gives its class loader, before the
        // application context exists.
        final ClassLoader loader = AppFactory.install(
                resources.applicationInfo(packageName, dataDir), ownLoader);
        Thread.currentThread().setContextClassLoader(loader);
        ContextImpl appContext =
                new ContextImpl(packageName, apkPath, dataDir, loader, mainLooper, resources);
        initZipPathValidatorCallback(
                resources.applicationInfo(packageName, dataDir).targetSdkVersion);
        // AOSP handleBindApplication: the network security config, before the app's code.
        android.security.net.config.NetworkSecurityConfigProvider.install(appContext);
        Application app = AppFactory.application(loader, applicationClass);
        access.attachApplication(app, appContext);
        appContext.setOuterContext(app);
        appContext.setApplication(app);
        ApplicationPackageManager pm = resources.packageManager(packageName, dataDir);
        // AOSP handleBindApplication: providers between attachBaseContext and onCreate.
        Broadcasts.registerManifest(app, pm);
        Services.init(app, appContext, pm);
        AppThread.init(mainLooper);
        if (background) {
            // AOSP: the process attaches to the activity manager before handleBindApplication
            // installs its providers, so a provider that fails while the app's handler keeps
            // the process going leaves it reachable and under the idle rules. The broker's
            // work waits on the main thread; its provider requests wait for the install
            // (Providers.own).
            Log.i(TAG, "Started in the background for another app or process");
            AppThread.attach();
        }
        Providers.install(app, pm);
        app.onCreate();
        SyncManager.appStarted(mainLooper);
        sState = new AppState(access, packageName, apkPath, dataDir, loader, mainLooper,
                resources, app, pm, activityClass, theme, label);
        if (background) {
            startLaunches(packageName, null, mainLooper);
            Processes.startInbox(new Handler(mainLooper), loader);
            Looper.loop();
            return;
        }

        android.content.pm.ActivityInfo info = null;
        Intent intent = null;
        // Started for another process's envelope: its activities, the last on top.
        java.util.ArrayList<android.content.pm.ActivityInfo> belowInfos =
                new java.util.ArrayList<>();
        java.util.ArrayList<Intent> belowIntents = new java.util.ArrayList<>();
        // Its activities' envelope waits in the inbox.
        final Processes.Envelope first = startKind == Processes.ACTIVITY
                ? Processes.receive(loader) : null;
        if (first != null) {
            Log.i(TAG, "Started by another process of the app");
            ActivityTask.offerActivationToken(first.token);
            for (Intent i : first.intents) {
                java.util.List<android.content.pm.ResolveInfo> found = pm.queryOwn(i,
                        android.content.pm.PackageManager.MATCH_DEFAULT_ONLY);
                if (found.isEmpty()) {
                    Log.w(TAG, "No activity handles " + i);
                    continue;
                }
                if (info != null) {
                    belowInfos.add(info);
                    belowIntents.add(intent);
                }
                info = found.get(0).activityInfo;
                intent = i.setComponent(new ComponentName(packageName, info.name));
            }
        }
        if (info == null && !Processes.isMainProcess()) {
            Log.w(TAG, "Nothing to start in this process");
            return;
        }
        // The options of `run` (index 8 on) become an Intent. Their extras are the caller's
        // whichever activity ends up starting, so a resolved activity takes them as they are
        // and the launcher activity gets them on top of the ACTION_MAIN intent it needs.
        Intent parsed = null;
        if (args.length > 8) {
            parsed = parseIntent(packageName, args, 8)
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            if (info == null) {
                java.util.List<android.content.pm.ResolveInfo> found = pm.queryOwn(parsed,
                        android.content.pm.PackageManager.MATCH_DEFAULT_ONLY);
                if (!found.isEmpty()) {
                    info = found.get(0).activityInfo;
                    intent = parsed.setComponent(new ComponentName(packageName, info.name));
                } else {
                    Log.w(TAG, "No activity handles " + parsed + ": starting the launcher activity");
                }
            }
        }
        if (info == null) {
            ManifestInfo.ActivityEntry entry =
                    pm.activity(new ComponentName(packageName, activityClass));
            if (entry != null) {
                info = entry.info;
            } else {
                info = new android.content.pm.ActivityInfo();
                info.applicationInfo = resources.applicationInfo(packageName, dataDir);
                info.packageName = packageName;
                info.name = activityClass;
                info.theme = theme;
            }
            intent = new Intent(Intent.ACTION_MAIN)
                    .addCategory(Intent.CATEGORY_LAUNCHER)
                    .setComponent(new ComponentName(packageName, info.name));
            if (parsed != null) {
                intent.putExtras(parsed);
            }
        }
        ActivityTask task = new ActivityTask(packageName, pm, window, mainLooper);
        Launcher launcher = new Launcher(access, packageName, apkPath, dataDir, loader,
                mainLooper, resources, app, window, task, info, intent, null, -1);
        task.start(launcher, belowInfos, belowIntents);
        startLaunches(packageName, task, mainLooper);
        Processes.startInbox(new Handler(mainLooper), loader);
        if (droiduin.explore.Explorer.ENABLED) {
            droiduin.explore.Explorer.start(mainLooper);
        }
        if (droiduin.explore.UiDump.ENABLED) {
            droiduin.explore.UiDump.start(mainLooper);
        }
        if (launcher.isResumed()) {
            Log.i(TAG, new StringBuilder("Resumed ")
                    .append(launcher.mComponent.flattenToShortString()).append(" in ")
                    .append((System.nanoTime() - start) / 1_000_000).append(" ms").toString());
        }
        Looper.loop();
    }

    /**
     * Main thread: a new task for this app's activity {@code intent} (its component set),
     * started for another app, whose result goes to the broker's result {@code remoteResult}
     * (0: none). Joins the running task if there is one. {@code window}: the caller's window
     * handle (null for none): Android shows the activity in the caller's task, so the new
     * task's window is a modal child of the caller's, unless the activity always starts a
     * task of its own ({@code singleTask}, {@code singleInstance}). A running task's window
     * stays as it is: it holds this app's own activities too.
     */
    static void startForOtherApp(Intent intent, String caller, long remoteResult,
            String window) {
        Log.i(TAG, "Starting " + intent.getComponent().flattenToShortString() + " for "
                + caller);
        if (ActivityTask.isRunning()) {
            ActivityTask.startForOtherApp(intent, caller, remoteResult);
            return;
        }
        java.util.List<android.content.pm.ResolveInfo> found = sState.pm.queryOwn(intent, 0);
        if (found.isEmpty()) {
            Log.w(TAG, "No activity for " + intent);
            if (remoteResult != 0) {
                AmClient.activityResult(remoteResult, android.app.Activity.RESULT_CANCELED, null);
            }
            return;
        }
        android.content.pm.ActivityInfo info = found.get(0).activityInfo;
        boolean ownTask = info.launchMode == android.content.pm.ActivityInfo.LAUNCH_SINGLE_TASK
                || info.launchMode == android.content.pm.ActivityInfo.LAUNCH_SINGLE_INSTANCE;
        openTask(info, intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK), remoteResult, caller,
                null, ownTask ? null : window);
    }

    /** {@link ActivityTask#startForCallback}: any thread; whether an activity takes it. */
    static boolean startForCallback(Intent intent,
            java.util.function.BiConsumer<Integer, Intent> result) {
        java.util.List<android.content.pm.ResolveInfo> found = sState.pm.queryOwn(intent, 0);
        if (found.isEmpty()) {
            return false;
        }
        final android.content.pm.ActivityInfo info = found.get(0).activityInfo;
        if (Processes.indexOf(info.processName) != Processes.index()) {
            Log.w(TAG, "Not starting " + info.name + " for a result here: another process's");
            return false;
        }
        intent.setComponent(new ComponentName(sState.packageName, info.name));
        new Handler(sState.mainLooper).post(() -> {
            if (ActivityTask.isRunning()) {
                ActivityTask.startForCallback(intent, info, result);
                return;
            }
            openTask(info, intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK), 0, null, result, null);
        });
        return true;
    }

    /**
     * Main thread: a new task for this app's activity {@code intent}, started after its last
     * task ended (by a service whose overlay window kept the app running).
     */
    static void startNewTask(Intent intent) {
        Log.i(TAG, "Starting a new task for " + intent);
        openLaunchTask(intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
    }

    /**
     * {@code startActivity} in a process that never had a task (any thread): the app's
     * activity of another process starts there, one of this process in a new task, and
     * anything else goes to other apps.
     */
    static void startWithoutTask(Intent[] intents) {
        final Intent last = intents[intents.length - 1];
        java.util.List<android.content.pm.ResolveInfo> found = sState.pm.queryOwn(last,
                android.content.pm.PackageManager.MATCH_DEFAULT_ONLY);
        if (found.isEmpty()) {
            if (!RemoteActivities.start(null, last, -1)) {
                throw new android.content.ActivityNotFoundException(
                        "No Activity found to handle " + last);
            }
            return;
        }
        int process = Processes.indexOf(found.get(0).activityInfo.processName);
        if (process != Processes.index()) {
            Processes.startActivities(process, intents, null);
            return;
        }
        new Handler(sState.mainLooper).post(() -> startNewTask(last));
    }

    /** Main thread: a new task for a launch's {@code intent}, or the launcher activity. */
    private static void openLaunchTask(Intent intent) {
        AppState st = sState;
        android.content.pm.ActivityInfo info = null;
        if (intent != null) {
            java.util.List<android.content.pm.ResolveInfo> found = st.pm.queryOwn(intent,
                    android.content.pm.PackageManager.MATCH_DEFAULT_ONLY);
            if (!found.isEmpty()) {
                info = found.get(0).activityInfo;
                intent.setComponent(new ComponentName(st.packageName, info.name));
            }
        }
        if (info == null) {
            ManifestInfo.ActivityEntry entry = st.activityClass.isEmpty() ? null
                    : st.pm.activity(new ComponentName(st.packageName, st.activityClass));
            if (entry == null) {
                Log.w(TAG, "Nothing to launch: the app has no launcher activity");
                return;
            }
            info = entry.info;
            intent = new Intent(Intent.ACTION_MAIN).addCategory(Intent.CATEGORY_LAUNCHER)
                    .setComponent(new ComponentName(st.packageName, info.name));
        }
        openTask(info, intent, 0, null, null, null);
    }

    /**
     * Main thread: opens a window and a task whose first activity is {@code info}; the window
     * a modal child of another app's window {@code parent} (a handle; null for none).
     */
    private static void openTask(android.content.pm.ActivityInfo info, Intent intent,
            long remoteResult, String remoteCaller,
            java.util.function.BiConsumer<Integer, Intent> resultCallback, String parent) {
        AppState st = sState;
        droiduin.display.Window window = !droiduin.display.Window.hasDisplay() ? null
                : droiduin.display.Window.open(title(st.label, st.packageName, st.resources),
                        st.packageName, st.resources.get(), st.theme,
                        () -> st.resources.applicationInfo(st.packageName, st.dataDir).icon,
                        parent);
        if (window == null) {
            window = droiduin.display.Window.headless(st.resources.get());
        }
        ActivityTask task = new ActivityTask(st.packageName, st.pm, window, st.mainLooper);
        Launcher launcher = new Launcher(st.access, st.packageName, st.apkPath, st.dataDir,
                st.loader, st.mainLooper, st.resources, st.app, window, task, info, intent,
                null, -1);
        launcher.mRemoteResult = remoteResult;
        launcher.mRemoteCaller = remoteCaller;
        launcher.mResultCallback = resultCallback;
        task.start(launcher, new java.util.ArrayList<>(), new java.util.ArrayList<>());
        synchronized (Launcher.class) {
            sLaunchTask = task;
        }
    }

    /**
     * A later {@code droiduin run} of this package (any thread): its activation token (empty
     * for none), then its intent options. Delivered on the main thread once the task runs.
     */
    public static void onLaunch(String[] message) {
        synchronized (Launcher.class) {
            if (sLaunchHandler == null) {
                sLaunches.add(message);
                return;
            }
        }
        postLaunch(message);
    }

    private static void startLaunches(String packageName, ActivityTask task, Looper looper) {
        java.util.ArrayList<String[]> queued;
        synchronized (Launcher.class) {
            sLaunchPackage = packageName;
            sLaunchTask = task;
            sLaunchHandler = new Handler(looper);
            queued = sLaunches;
            sLaunches = null;
        }
        for (String[] message : queued) {
            postLaunch(message);
        }
    }

    /**
     * Main process: droiduin-system has work for process {@code name} of the app (null: this
     * one), which attaches to it ({@code --background [--process <name>]}).
     */
    private static void attachFor(String name) {
        int index = name == null ? 0 : Processes.indexOf(name);
        if (index == 0) {
            AppThread.attach();
        } else {
            Processes.attach(index);
        }
    }

    private static void postLaunch(final String[] message) {
        sLaunchHandler.post(new Runnable() {
            @Override
            public void run() {
                String token = message[0].isEmpty() ? null : message[0];
                if (message.length >= 5 && BACKGROUND.equals(message[1])
                        && "--isolated".equals(message[2])) {
                    // droiduin-system starts an isolated service's process (see Processes).
                    try {
                        Processes.startIsolated(Integer.parseInt(message[3]), message[4]);
                    } catch (NumberFormatException e) {
                        Log.w(TAG, "Bad isolated process start: " + message[3]);
                    }
                    return;
                }
                if (message.length >= 2 && BACKGROUND.equals(message[1])) {
                    // droiduin-system has work for this app (see AppThread).
                    attachFor(message.length > 3 ? message[3] : null);
                    return;
                }
                Intent intent = message.length == 1 ? null
                        : parseIntent(sLaunchPackage, message, 1)
                                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
                if (!ActivityTask.isRunning()) {
                    // Only in the background so far, or the last task ended.
                    ActivityTask.offerActivationToken(token);
                    openLaunchTask(intent);
                    return;
                }
                if (intent == null) {
                    Log.i(TAG, "Launched again: raising the window");
                    sLaunchTask.raise(token);
                    return;
                }
                Log.i(TAG, "Launched again with " + intent);
                sLaunchTask.startExternal(intent, token);
            }
        });
    }

    /**
     * The intent that {@code droiduin run} options from {@code args[from]} on describe:
     * {@code --action}, {@code --data} (a URI), {@code --type}, {@code --component} (a class,
     * {@code .Name} relative to the package), {@code --extra key=value} (a string),
     * {@code --ei}, {@code --el}, {@code --ez} (int, long, boolean). A {@code file:} URI
     * without a type gets the type of its extension.
     */
    public static Intent parseIntent(String packageName, String[] args, int from) {
        Intent intent = new Intent();
        String data = null;
        String type = null;
        for (int i = from; i + 1 < args.length; i += 2) {
            String value = args[i + 1];
            int eq = value.indexOf('=');
            String key = eq < 0 ? value : value.substring(0, eq);
            String extra = eq < 0 ? "" : value.substring(eq + 1);
            switch (args[i]) {
                case "--action" -> intent.setAction(value);
                case "--data" -> data = value;
                case "--type" -> type = value;
                case "--component" -> intent.setComponent(new ComponentName(packageName,
                        value.startsWith(".") ? packageName + value
                                : value.indexOf('.') < 0 ? packageName + "." + value : value));
                case "--extra" -> intent.putExtra(key, extra);
                case "--ei" -> intent.putExtra(key, Integer.parseInt(extra));
                case "--el" -> intent.putExtra(key, Long.parseLong(extra));
                case "--ez" -> intent.putExtra(key, Boolean.parseBoolean(extra));
                default -> Log.w(TAG, "Unknown intent option " + args[i]);
            }
        }
        android.net.Uri uri = data == null ? null : android.net.Uri.parse(data);
        if (type == null && uri != null && "file".equals(uri.getScheme())) {
            String ext = android.webkit.MimeTypeMap.getFileExtensionFromUrl(data);
            type = android.webkit.MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext);
        }
        if (uri != null || type != null) {
            intent.setDataAndType(uri, type);
        }
        return intent;
    }

    /**
     * {@code intent} as {@link #parseIntent} options (for the shortcuts store): action, data,
     * type, a component of {@code packageName}, and string, int, long and boolean extras;
     * other extras are left out.
     */
    public static java.util.List<String> intentArgs(Intent intent, String packageName) {
        java.util.ArrayList<String> out = new java.util.ArrayList<>();
        if (intent.getAction() != null) {
            out.add("--action");
            out.add(intent.getAction());
        }
        if (intent.getDataString() != null) {
            out.add("--data");
            out.add(intent.getDataString());
        }
        if (intent.getType() != null) {
            out.add("--type");
            out.add(intent.getType());
        }
        ComponentName c = intent.getComponent();
        if (c != null && c.getPackageName().equals(packageName)) {
            out.add("--component");
            out.add(c.getClassName());
        }
        android.os.Bundle extras = intent.getExtras();
        if (extras != null) {
            for (String key : extras.keySet()) {
                Object v = extras.get(key);
                String opt = v instanceof String ? "--extra" : v instanceof Integer ? "--ei"
                        : v instanceof Long ? "--el" : v instanceof Boolean ? "--ez" : null;
                if (opt == null) {
                    Log.w(TAG, "Shortcut extra " + key + " (" + v + ") is not kept");
                    continue;
                }
                out.add(opt);
                out.add(key + "=" + v);
            }
        }
        return out;
    }

    /** The window title: the label (resolving {@code @<id>}), else the package name. */
    private static String title(String label, String packageName,
            ContextImpl.SharedResources resources) {
        return label.startsWith("@") ? resolveLabel(label, packageName, resources.get())
                : label.isEmpty() ? packageName : label;
    }

    /**
     * {@code label} as {@link #main} takes it, resolved through {@code res}: the string
     * resource's text for {@code @<id>}, else the literal text, else the package name.
     */
    static String resolveLabel(String label, String packageName,
            android.content.res.Resources res) {
        if (label.startsWith("@")) {
            try {
                return res.getText(Integer.decode(label.substring(1))).toString();
            } catch (RuntimeException e) {
                Log.w(TAG, "Cannot resolve the label " + label + ": " + e);
                return packageName;
            }
        }
        return label.isEmpty() ? packageName : label;
    }

    /**
     * Display metrics until a window reports its real size, at the device density
     * ({@link android.util.DisplayMetrics#DENSITY_DEVICE_STABLE}: {@code droiduin.density}
     * times 160 dpi, default 160) with {@code density = densityDpi / 160} as on Android: the
     * size new windows open at (the settings' default, 450x800 dp), or headless a fixed
     * 420x900 dp display that test layouts are written against.
     */
    private static android.util.DisplayMetrics defaultMetrics(boolean headless) {
        android.util.DisplayMetrics m = new android.util.DisplayMetrics();
        m.densityDpi = android.util.DisplayMetrics.DENSITY_DEVICE_STABLE;
        float density = m.densityDpi * android.util.DisplayMetrics.DENSITY_DEFAULT_SCALE;
        m.density = density;
        m.scaledDensity = density;
        m.xdpi = m.ydpi = m.densityDpi;
        m.widthPixels = Math.round((headless ? 420 : 450) * density);
        m.heightPixels = Math.round((headless ? 900 : 800) * density);
        return m;
    }
}
