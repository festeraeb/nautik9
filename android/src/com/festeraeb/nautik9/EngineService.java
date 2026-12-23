package com.festeraeb.nautik9;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Intent;
import android.content.pm.PackageInstaller;
import android.content.pm.ServiceInfo;
import android.os.Build;
import android.os.IBinder;

import java.io.File;
import java.io.FileInputStream;
import java.io.InputStream;
import java.io.OutputStream;
import java.security.MessageDigest;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;

/**
 * Keeps the app process in the foreground while the server and the on-device model run.
 * Without it Android kills the whole app ("excessive cpu" phantom-process kill) as soon as the
 * model works hard while you are in another app or the screen is off.
 *
 * It also starts the server itself (so it can run with no screen open: after a reboot with remote
 * care on, see BootReceiver) and every 20 s asks the server for device actions the home fleet
 * queued (GET /api/admin/pending). An install_apk action opens an installer session; Android shows
 * its own confirmation and InstallResult reports the outcome.
 */
public class EngineService extends Service {
    private static final String CHANNEL = "engines";
    /** New-mail notifications (the Mail tab's "Notify me of new mail"); the user can silence it in system settings. */
    private static final String MAIL_CHANNEL = "mail";
    private static final int MAIL_NOTE_BASE = 4000;
    private int mailNotes = 0;
    private static final long POLL_MS = 5_000;
    /** Action ids already handed to the installer by this process (not started twice). */
    private static final Set<String> handed = ConcurrentHashMap.newKeySet();
    private Thread poller;
    private Boolean shownRemoteCare;

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        NotificationManager nm = getSystemService(NotificationManager.class);
        nm.createNotificationChannel(new NotificationChannel(CHANNEL, "NautiK9 server", NotificationManager.IMPORTANCE_LOW));
        boolean rc = Engines.remoteCareOn(this);
        shownRemoteCare = rc;
        if (Build.VERSION.SDK_INT >= 34) startForeground(1, notification(rc), ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE);
        else startForeground(1, notification(rc));
        new Thread(() -> {
            try {
                Engines.get(this).startAll();
                // First start of a new build: run the internal button self-test once (it turns Wireless debugging on if it fails).
                try {
                    Thread.sleep(6000);
                } catch (InterruptedException e) {
                    return;
                }
                SelfTest.afterUpdateIfNeeded(this);
            } catch (Exception ignored) {
                // MainActivity shows the error when it is open; the poll below retries nothing by itself.
            }
        }, "engines-start").start();
        AlarmTick.arm(this);
        synchronized (this) {
            if (poller == null || !poller.isAlive()) {
                poller = new Thread(this::pollLoop, "remote-care-poll");
                poller.setDaemon(true);
                poller.start();
            }
        }
        return START_STICKY;
    }

    private Notification notification(boolean remoteCare) {
        PendingIntent open = PendingIntent.getActivity(this, 0, new Intent(this, MainActivity.class), PendingIntent.FLAG_IMMUTABLE);
        return new Notification.Builder(this, CHANNEL)
                .setContentTitle("NautiK9 is running")
                .setContentText(remoteCare ? "Remote care on: answers the home fleet over Tailscale" : "Server and on-device model, on this phone only")
                .setSmallIcon(getApplicationInfo().icon)
                .setContentIntent(open)
                .setOngoing(true)
                .build();
    }

    private void pollLoop() {
        while (!Thread.currentThread().isInterrupted()) {
            try {
                Thread.sleep(POLL_MS);
            } catch (InterruptedException e) {
                return;
            }
            try {
                boolean rc = Engines.remoteCareOn(this);
                if (shownRemoteCare == null || rc != shownRemoteCare) {
                    shownRemoteCare = rc;
                    getSystemService(NotificationManager.class).notify(1, notification(rc));
                }
                WirelessDebug.tick(this);
                try {
                    SarAlarm.apply(this, Engines.get(this).adminGet("/api/alarm/pending"));
                } catch (RuntimeException ignored) {
                    // the search alarm must never stop the loop, nor the loop the alarm
                }
                pollOnce();
                try {
                    pollMail();
                } catch (Exception ignored) {
                    // No mail module answer this round: the notices stay queued on the server.
                }
            } catch (Exception ignored) {
                // Server not up yet, or a malformed answer: try again next round.
            }
        }
    }

    /**
     * Mail notices the server collected (GET /api/mail/notices, which also clears them): one phone
     * notification per message. The server only queues mail the sorter marked important or
     * needs-reply (or everything, for a mailbox the owner set to "all"). The title is the sender's
     * name and the text the subject: no body text is ever put in a notification. Tapping opens the
     * Mail tab. Nothing is fetched from the mail server here; the server's own checker does that.
     */
    private void pollMail() throws Exception {
        String body = Engines.get(this).adminGet("/api/mail/notices");
        if (body == null) return;
        org.json.JSONArray notices = new org.json.JSONObject(body).optJSONArray("notices");
        if (notices == null || notices.length() == 0) return;
        NotificationManager nm = getSystemService(NotificationManager.class);
        nm.createNotificationChannel(new NotificationChannel(MAIL_CHANNEL, "Important mail", NotificationManager.IMPORTANCE_HIGH));
        PendingIntent open = PendingIntent.getActivity(this, 2, new Intent(this, MainActivity.class).putExtra("tab", "mail"), PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        for (int k = 0; k < notices.length(); k++) {
            org.json.JSONObject n = notices.getJSONObject(k);
            String from = n.optString("from", "New mail");
            int lt = from.indexOf(" <");
            if (lt > 0) from = from.substring(0, lt);
            String kind = n.optBoolean("needs_reply") ? "Reply needed" : (n.optBoolean("important") ? "Important" : "New mail");
            Notification note = new Notification.Builder(this, MAIL_CHANNEL)
                    .setContentTitle(from)
                    .setContentText(n.optString("subject", "(no subject)"))
                    .setSubText(kind + " \u00b7 " + n.optString("account", ""))
                    .setSmallIcon(getApplicationInfo().icon)
                    .setContentIntent(open)
                    .setAutoCancel(true)
                    .build();
            nm.notify(MAIL_NOTE_BASE + (mailNotes++ % 20), note);
        }
    }

    private void pollOnce() throws Exception {
        String body = Engines.get(this).adminGet("/api/admin/pending");
        if (body == null) return;
        org.json.JSONArray actions = new org.json.JSONObject(body).optJSONArray("actions");
        if (actions == null) return;
        for (int k = 0; k < actions.length(); k++) {
            org.json.JSONObject a = actions.getJSONObject(k);
            String id = a.optString("id");
            String kind = a.optString("kind");
            if (id.isEmpty() || !handed.add(id)) continue;
            if (kind.startsWith("wireless_debug_") || "self_test".equals(kind)) {
                // Prompt, switch-off and self-test requests from the fleet (debug_api.rs); each runs on its own thread.
                new Thread(() -> {
                    try {
                        if ("self_test".equals(kind)) SelfTest.run(this, "request", id);
                        else WirelessDebug.handleAction(this, a);
                    } catch (Exception e) {
                        reportDone(this, id, false, kind + " failed: " + e);
                    }
                }, "device-action").start();
                continue;
            }
            if ("wake_model".equals(kind)) {
                // The server's model chain found the on-device model asleep (home unreachable or busy).
                Engines.get(this).ensureLlm();
                reportDone(this, id, true, "starting the on-device model");
                continue;
            }
            if (!"install_apk".equals(kind)) continue;
            try {
                install(id, a.getString("path"), a.getString("sha256"));
            } catch (Exception e) {
                reportDone(this, id, false, "could not start the install: " + e);
            }
        }
    }

    /** Copy the APK into an installer session, checking its sha256 again on the way, and commit. */
    private void install(String id, String path, String sha256) throws Exception {
        File f = new File(path);
        PackageInstaller pi = getPackageManager().getPackageInstaller();
        PackageInstaller.SessionParams params = new PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL);
        params.setAppPackageName(getPackageName());
        params.setSize(f.length());
        int sid = pi.createSession(params);
        try (PackageInstaller.Session s = pi.openSession(sid)) {
            MessageDigest md = MessageDigest.getInstance("SHA-256");
            try (InputStream in = new FileInputStream(f); OutputStream out = s.openWrite("base.apk", 0, f.length())) {
                byte[] b = new byte[1 << 16];
                for (int n; (n = in.read(b)) > 0; ) {
                    md.update(b, 0, n);
                    out.write(b, 0, n);
                }
                s.fsync(out);
            }
            StringBuilder hex = new StringBuilder();
            for (byte x : md.digest()) hex.append(String.format("%02x", x));
            if (!hex.toString().equalsIgnoreCase(sha256)) {
                s.abandon();
                reportDone(this, id, false, "sha256 mismatch on the phone; not installed");
                return;
            }
            Intent result = new Intent(this, InstallResult.class).putExtra(InstallResult.EXTRA_ACTION_ID, id);
            // Mutable: the installer fills in the status extras. The intent is explicit, so this is allowed.
            PendingIntent pend = PendingIntent.getBroadcast(this, sid, result, PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_MUTABLE);
            s.commit(pend.getIntentSender());
        }
    }

    /** POST /api/admin/pending/{id}/done. Network: call off the main thread. */
    static void reportDone(android.content.Context c, String id, boolean ok, String detail) {
        try {
            String json = new org.json.JSONObject().put("ok", ok).put("detail", detail).toString();
            Engines.get(c).adminPost("/api/admin/pending/" + java.net.URLEncoder.encode(id, "UTF-8") + "/done", json);
        } catch (Exception ignored) {
        }
    }

    @Override
    public void onDestroy() {
        synchronized (this) {
            if (poller != null) poller.interrupt();
        }
        super.onDestroy();
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }
}
