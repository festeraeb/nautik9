package com.festeraeb.nautik9;

import android.app.AlarmManager;
import android.app.PendingIntent;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.os.PowerManager;
import android.os.SystemClock;

/**
 * Wakes the phone for a moment about once a minute, so a search alarm arrives while it sleeps
 * (EngineService's own 5 s loop stands still then). Also takes the notification's stop button.
 */
public class AlarmTick extends BroadcastReceiver {
    static final String ANSWER = "com.festeraeb.nautik9.ALARM_ANSWER";
    private static final long EVERY_MS = 60_000;

    static void arm(Context c) {
        AlarmManager am = c.getSystemService(AlarmManager.class);
        PendingIntent p = PendingIntent.getBroadcast(c, 5, new Intent(c, AlarmTick.class), PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        try {
            am.setExactAndAllowWhileIdle(AlarmManager.ELAPSED_REALTIME_WAKEUP, SystemClock.elapsedRealtime() + EVERY_MS, p);
        } catch (SecurityException e) {
            am.setAndAllowWhileIdle(AlarmManager.ELAPSED_REALTIME_WAKEUP, SystemClock.elapsedRealtime() + EVERY_MS, p);
        }
    }

    @Override
    public void onReceive(Context c, Intent i) {
        Context app = c.getApplicationContext();
        if (i != null && ANSWER.equals(i.getAction())) {
            SarAlarm.answer(app, i.getStringExtra("case"));
            return;
        }
        arm(app);
        PowerManager.WakeLock w = app.getSystemService(PowerManager.class).newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "nautik9:alarm-tick");
        w.acquire(25_000);
        new Thread(() -> {
            try {
                String b = Engines.get(app).adminPost("/api/alarm/check", "{}");
                if (b == null) app.startForegroundService(new Intent(app, EngineService.class));   // the server is not up
                SarAlarm.apply(app, b);
                Thread.sleep(8000);   // a slow link: the read goes on in the server
                SarAlarm.apply(app, Engines.get(app).adminGet("/api/alarm/pending"));
            } catch (InterruptedException | RuntimeException ignored) {
                // the next tick tries again
            } finally {
                if (w.isHeld()) w.release();
            }
        }, "alarm-tick").start();
    }
}
