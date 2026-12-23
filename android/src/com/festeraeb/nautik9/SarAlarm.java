package com.festeraeb.nautik9;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.Context;
import android.content.Intent;
import android.content.res.AssetFileDescriptor;
import android.media.AudioAttributes;
import android.media.AudioManager;
import android.media.MediaPlayer;
import android.os.PowerManager;
import android.os.SystemClock;
import android.os.VibrationEffect;
import android.os.Vibrator;

import org.json.JSONArray;
import org.json.JSONObject;

/**
 * The siren and "CESARops activated" for a real search (alarm_api.rs says when). It plays as an
 * alarm, so silent mode does not mute it, at full alarm volume, until the owner presses the button
 * (AlarmActivity, or the notification). Unanswered, it sounds 10 minutes, rests 5, and starts again.
 */
final class SarAlarm {
    private static final String CHANNEL = "sar-alarm";
    private static final int NOTE = 5001;
    private static final long SOUND_MS = 10 * 60_000, REST_MS = 5 * 60_000;
    private static MediaPlayer player;
    private static PowerManager.WakeLock awake;
    private static String current;
    private static long since, restUntil;
    private static int volumeBefore = -1;
    private static boolean tidied;

    private SarAlarm() {}

    /** Read what should sound and make it so. {@code body} is the answer of /api/alarm/pending or /check. */
    static synchronized void apply(Context c, String body) {
        if (body == null) return;
        JSONObject first;
        try {
            JSONArray a = new JSONObject(body).getJSONArray("alarms");
            first = a.length() == 0 ? null : a.getJSONObject(0);
        } catch (Exception e) {
            return;
        }
        tidy(c);
        long t = SystemClock.elapsedRealtime();
        if (first == null) {
            restUntil = 0;
            if (current != null) stop(c, true);   // answered elsewhere, or the case was ended
            return;
        }
        String id = first.optString("case");
        if (id.equals(current)) {
            if (t - since > SOUND_MS) {
                stop(c, false);
                restUntil = t + REST_MS;
            }
            return;
        }
        if (t < restUntil) return;
        if (current != null) stop(c, true);
        start(c, id, first.optString("kind"), first.optBoolean("quiet"), first.optBoolean("test"));
    }

    /** Once in each run of the app: if the last run was killed while it sounded, put the volume back and take its notice away. */
    private static void tidy(Context c) {
        if (tidied) return;
        tidied = true;
        android.content.SharedPreferences p = c.getSharedPreferences(CHANNEL, Context.MODE_PRIVATE);
        int v = p.getInt("volume_before", -1);
        if (v >= 0) {
            try { c.getSystemService(AudioManager.class).setStreamVolume(AudioManager.STREAM_ALARM, v, 0); } catch (RuntimeException ignored) { }
            p.edit().remove("volume_before").commit();
        }
        c.getSystemService(NotificationManager.class).cancel(NOTE);   // an alarm that is still due shows a new one at once
    }

    private static void start(Context c, String id, String kind, boolean quiet, boolean test) {
        current = id;
        since = SystemClock.elapsedRealtime();
        awake = c.getSystemService(PowerManager.class).newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "nautik9:sar-alarm");
        awake.acquire(SOUND_MS + 60_000);
        note(c, id, kind, quiet, test);
        if (!quiet) {
            try {
                AudioManager am = c.getSystemService(AudioManager.class);
                volumeBefore = am.getStreamVolume(AudioManager.STREAM_ALARM);
                c.getSharedPreferences(CHANNEL, Context.MODE_PRIVATE).edit().putInt("volume_before", volumeBefore).commit();
                am.setStreamVolume(AudioManager.STREAM_ALARM, am.getStreamMaxVolume(AudioManager.STREAM_ALARM), 0);
            } catch (RuntimeException ignored) {
                volumeBefore = -1;   // not allowed to change it now: sound at the volume it has
            }
            AudioAttributes attrs = new AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_ALARM).setContentType(AudioAttributes.CONTENT_TYPE_SONIFICATION).build();
            try (AssetFileDescriptor f = c.getResources().openRawResourceFd(R.raw.sar_alarm)) {
                player = new MediaPlayer();
                player.setAudioAttributes(attrs);
                player.setDataSource(f.getFileDescriptor(), f.getStartOffset(), f.getLength());
                player.setLooping(true);
                player.prepare();
                player.start();
            } catch (Exception e) {
                android.util.Log.e("nautik9", "SAR alarm: the siren could not play", e);
            }
            c.getSystemService(Vibrator.class).vibrate(VibrationEffect.createWaveform(new long[]{0, 800, 300, 800, 600}, 0), attrs);
        }
        post(c, "sounding", id);
    }

    private static void note(Context c, String id, String kind, boolean quiet, boolean test) {
        NotificationManager nm = c.getSystemService(NotificationManager.class);
        NotificationChannel ch = new NotificationChannel(CHANNEL, "Search and rescue alarm", NotificationManager.IMPORTANCE_HIGH);
        ch.setSound(null, null);   // the siren is played by SarAlarm, as an alarm
        ch.setLockscreenVisibility(Notification.VISIBILITY_PUBLIC);
        nm.createNotificationChannel(ch);
        int once = PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT;
        PendingIntent open = PendingIntent.getActivity(c, 3, new Intent(c, AlarmActivity.class).putExtra("case", id).putExtra("kind", kind).putExtra("test", test)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK | Intent.FLAG_ACTIVITY_CLEAR_TOP), once);
        PendingIntent answer = PendingIntent.getBroadcast(c, 4, new Intent(c, AlarmTick.class).setAction(AlarmTick.ANSWER).putExtra("case", id), once);
        Notification.Builder b = new Notification.Builder(c, CHANNEL)
                .setContentTitle(test || quiet ? "TEST of the search alarm" : "CESARops activated")
                .setContentText(kind)
                .setSmallIcon(c.getApplicationInfo().icon)
                .setCategory(Notification.CATEGORY_ALARM)
                .setVisibility(Notification.VISIBILITY_PUBLIC)
                .setOngoing(true)
                .setContentIntent(open)
                .addAction(new Notification.Action.Builder(null, "I'm awake: stop", answer).build());
        if (!quiet) b.setFullScreenIntent(open, true);
        nm.notify(NOTE, b.build());
    }

    /** The owner pressed the button. */
    static void answer(Context c, String id) {
        synchronized (SarAlarm.class) {
            tidy(c);   // the notice of a run that was killed: its button must work too
            if (id != null && id.equals(current)) stop(c, true);
        }
        post(c, "answered", id);
    }

    private static void stop(Context c, boolean clearNote) {
        if (player != null) {
            try { player.stop(); } catch (IllegalStateException ignored) { }
            player.release();
            player = null;
        }
        c.getSystemService(Vibrator.class).cancel();
        if (volumeBefore >= 0) {
            try { c.getSystemService(AudioManager.class).setStreamVolume(AudioManager.STREAM_ALARM, volumeBefore, 0); } catch (RuntimeException ignored) { }
            volumeBefore = -1;
            c.getSharedPreferences(CHANNEL, Context.MODE_PRIVATE).edit().remove("volume_before").commit();
        }
        if (awake != null && awake.isHeld()) awake.release();
        awake = null;
        current = null;
        if (clearNote) c.getSystemService(NotificationManager.class).cancel(NOTE);
    }

    private static void post(Context c, String what, String id) {
        Context app = c.getApplicationContext();
        new Thread(() -> {
            // the button must count even if the server is busy for a moment
            for (int k = 0; k < 20; k++) {
                if (Engines.get(app).adminPost("/api/alarm/" + what, "{\"case\":" + JSONObject.quote(id == null ? "" : id) + "}") != null) return;
                try { Thread.sleep(3000); } catch (InterruptedException e) { return; }
            }
        }, "sar-alarm-" + what).start();
    }
}
