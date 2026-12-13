package droiduin.ndk;

import android.os.Handler;
import android.os.Looper;
import android.util.Log;
import android.view.Choreographer;

import java.util.Arrays;

/**
 * The frame clock behind native {@code AChoreographer}s ({@code ndk/shim/choreographer.rs}):
 * a native choreographer asks for the next frame with {@link #request} (from its own
 * thread), and the main thread's {@link Choreographer} reports that frame's time back
 * through {@link #nFrame}, which wakes the choreographer's looper.
 *
 * <p>Diagnostic ({@code NFrames}): every request is timestamped and its callback timed, so a
 * log window shows whether the requester runs on the display's vsync grid (median inter-request
 * 16.7 ms) or on a frame cap of its own (33.3 ms), and how long the request waited for the
 * callback. One line per frame, and one summary per 9 s window. The per-frame lines used to be
 * capped at 200 a window, which truncated every window to its first 200 frames and left 5-6 s
 * holes in the log; a frame window cannot be delimited from a log with holes, so the cap is now
 * the sample array's bound (4096) and nothing is dropped at the frame rates this device reaches.
 */
public final class NativeFrames {
    static {
        droiduin.Native.bind(NativeFrames.class);
    }

    private static final String TAG = "NFrames";
    /** A summary covers this much wall time (one measurement window). */
    private static final long WINDOW_NS = 9_000_000_000L;
    /** Samples held per window (well above 9 s at any frame rate seen here). */
    private static final int MAX_SAMPLES = 4096;
    /** Per-frame lines per window. Equal to the sample bound, so every frame is printed. */
    private static final int MAX_LINES = MAX_SAMPLES;
    /** Choreographers a process is expected to use; intervals are per handle. */
    private static final int MAX_HANDLES = 8;

    private static final Object sStats = new Object();
    private static long sWindowStart;
    private static int sWindow;
    private static int sReqs;
    private static int sFrames;
    private static int sIvs;
    private static int sLats;
    private static final long[] sIv = new long[MAX_SAMPLES];
    private static final long[] sLat = new long[MAX_SAMPLES];
    private static final long[] sHandleId = new long[MAX_HANDLES];
    private static final long[] sHandleAt = new long[MAX_HANDLES];
    private static int sHandles;

    /** Made on first use: the class may initialize (binding its natives) before the main looper. */
    private static Handler sMain;

    private NativeFrames() {}

    /** Called natively, from any thread: one frame for choreographer {@code handle}. */
    private static void request(final long handle) {
        final long reqNs = System.nanoTime();
        noteRequest(handle, reqNs);
        final Choreographer.FrameCallback callback = new Choreographer.FrameCallback() {
            @Override
            public void doFrame(long frameTimeNanos) {
                noteFrame(handle, reqNs, System.nanoTime(), frameTimeNanos);
                nFrame(handle, frameTimeNanos);
            }
        };
        if (Looper.myLooper() == Looper.getMainLooper()) {
            Choreographer.getInstance().postFrameCallback(callback);
            return;
        }
        Handler main;
        synchronized (NativeFrames.class) {
            if (sMain == null) {
                sMain = new Handler(Looper.getMainLooper());
            }
            main = sMain;
        }
        main.post(new Runnable() {
            @Override
            public void run() {
                Choreographer.getInstance().postFrameCallback(callback);
            }
        });
    }

    /** Records a request and its interval from the same handle's previous request. */
    private static void noteRequest(long handle, long reqNs) {
        synchronized (sStats) {
            if (sWindowStart == 0) {
                sWindowStart = reqNs;
                sWindow++;
            }
            int i = 0;
            while (i < sHandles && sHandleId[i] != handle) {
                i++;
            }
            if (i == sHandles && sHandles < MAX_HANDLES) {
                sHandleId[sHandles] = handle;
                i = sHandles++;
            }
            if (i < sHandles) {
                long last = sHandleAt[i];
                if (last != 0 && sIvs < MAX_SAMPLES) {
                    sIv[sIvs++] = reqNs - last;
                }
                sHandleAt[i] = reqNs;
            }
            sReqs++;
        }
    }

    /** Records a callback's latency, prints the frame line, and closes the window on time. */
    private static void noteFrame(long handle, long reqNs, long cbNs, long frameTimeNanos) {
        synchronized (sStats) {
            if (sWindowStart == 0) {
                sWindowStart = reqNs;
                sWindow++;
            }
            final long lat = cbNs - reqNs;
            if (sLats < MAX_SAMPLES) {
                sLat[sLats++] = lat;
            }
            if (sFrames < MAX_LINES) {
                Log.i(TAG, "i=" + sFrames + " req=" + reqNs + " cb=" + cbNs
                        + " d_ns=" + lat + " ft=" + frameTimeNanos + " h=" + handle);
            }
            sFrames++;
            if (cbNs - sWindowStart >= WINDOW_NS) {
                summarize(cbNs);
            }
        }
    }

    /** One line: the medians and the request count for the window just closed. */
    private static void summarize(long nowNs) {
        final long medIv = median(sIv, sIvs);
        final long medLat = median(sLat, sLats);
        int fast = 0;
        for (int i = 0; i < sIvs; i++) {
            if (sIv[i] < 25_000_000L) {
                fast++;
            }
        }
        Log.i(TAG, "SUMMARY win=" + sWindow + " reqs=" + sReqs + " frames=" + sFrames
                + " ivs=" + sIvs + " med_req_ns=" + medIv + " med_req_us=" + medIv / 1_000
                + " med_lat_ns=" + medLat + " med_lat_us=" + medLat / 1_000
                + " fast=" + (sIvs == 0 ? 0 : fast * 100 / sIvs) + "%");
        sWindow++;
        sWindowStart = nowNs;
        sReqs = 0;
        sFrames = 0;
        sIvs = 0;
        sLats = 0;
        sHandles = 0;
        Arrays.fill(sHandleAt, 0);
    }

    /** The median of the first {@code n} entries, sorted in place (the window is over). */
    private static long median(long[] values, int n) {
        if (n == 0) {
            return 0;
        }
        Arrays.sort(values, 0, n);
        return values[n / 2];
    }

    private static native void nFrame(long handle, long frameTimeNanos);
}
