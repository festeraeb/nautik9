package com.festeraeb.nautik9;

import android.app.Activity;
import android.content.Intent;
import android.content.pm.ApplicationInfo;
import android.content.pm.PackageManager;
import android.net.Uri;
import android.os.Bundle;
import android.webkit.WebResourceRequest;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;

/** Starts the on-phone server (and the offline model, if present) and shows its page. */
public class MainActivity extends Activity {
    private static final String HOME = "http://127.0.0.1:" + Engines.SERVER_PORT;
    private WebView web;
    private Bridge bridge;
    private android.net.ConnectivityManager.NetworkCallback netWatch;
    private android.net.ConnectivityManager.NetworkCallback vpnWatch;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        // Debuggable builds only: the page can be inspected and driven over adb (DevTools / Playwright).
        if ((getApplicationInfo().flags & ApplicationInfo.FLAG_DEBUGGABLE) != 0) {
            WebView.setWebContentsDebuggingEnabled(true);
        }
        web = new WebView(this);
        WebSettings s = web.getSettings();
        s.setJavaScriptEnabled(true);
        s.setDomStorageEnabled(true);
        s.setAllowFileAccess(false);
        s.setMediaPlaybackRequiresUserGesture(false);
        web.setWebChromeClient(new android.webkit.WebChromeClient() {
            @Override
            public void onPermissionRequest(android.webkit.PermissionRequest request) {
                Uri origin = request.getOrigin();
                String host = origin != null ? origin.getHost() : "";
                if ("127.0.0.1".equals(host) || "localhost".equals(host) || "cesarops.com".equals(host)) {
                    runOnUiThread(() -> request.grant(request.getResources()));
                } else {
                    request.deny();
                }
            }
        });
        bridge = new Bridge(this, Engines.get(this));
        bridge.attach(web);
        web.addJavascriptInterface(bridge, "NautiK9Android");
        // The page talks to a server on this phone; it must keep working with no network at all.
        web.setNetworkAvailable(true);
        web.setWebViewClient(new WebViewClient() {
            @Override
            public boolean shouldOverrideUrlLoading(WebView view, WebResourceRequest req) {
                Uri u = req.getUrl();
                if (u.toString().startsWith(HOME + "/")) return false;
                // Frames inside the page (the God's Eye globe and stream through the app's loopback relays)
                // load in place; only a top-level link leaves for another app.
                if (!req.isForMainFrame()) return false;
                if ("127.0.0.1".equals(u.getHost()) && "http".equals(u.getScheme())) return false;
                // Anything else (sms:, web links) goes to the phone's own apps, never into this WebView.
                try {
                    startActivity(new Intent(Intent.ACTION_VIEW, u));
                } catch (RuntimeException ignored) {
                }
                return true;
            }
        });
        web.loadData("<body style='background:#0b1220;color:#9fb3c8;font-family:sans-serif;padding:40px'>"
                + "Mack is waking up...</body>", "text/html", "utf-8");
        setContentView(web);

        java.util.List<String> ask = new java.util.ArrayList<>();
        if (checkSelfPermission(android.Manifest.permission.READ_SMS) != PackageManager.PERMISSION_GRANTED) ask.add(android.Manifest.permission.READ_SMS);
        if (checkSelfPermission(android.Manifest.permission.CAMERA) != PackageManager.PERMISSION_GRANTED) ask.add(android.Manifest.permission.CAMERA);
        if (checkSelfPermission(android.Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) ask.add(android.Manifest.permission.RECORD_AUDIO);
        // Android 13+: the "NautiK9 is running" notification needs this; the service runs either way.
        if (android.os.Build.VERSION.SDK_INT >= 33 && checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
            ask.add(android.Manifest.permission.POST_NOTIFICATIONS);
        }
        if (!ask.isEmpty()) requestPermissions(ask.toArray(new String[0]), 1);
        startForegroundService(new Intent(this, EngineService.class));
        watchNetwork();
        start();
    }

    private volatile String lastNetJson = "";

    /** Tell the page when the phone goes online or offline: window.n9OnNetwork({online, transport, metered}). */
    private void watchNetwork() {
        android.net.ConnectivityManager cm = (android.net.ConnectivityManager) getSystemService(CONNECTIVITY_SERVICE);
        netWatch = new android.net.ConnectivityManager.NetworkCallback() {
            private void push() {
                String json = Bridge.networkJson(MainActivity.this);
                if (json.equals(lastNetJson)) return;
                lastNetJson = json;
                runOnUiThread(() -> { if (web != null) web.evaluateJavascript("window.n9OnNetwork&&window.n9OnNetwork(" + json + ")", null); });
                nexusNetwork(json);
            }
            @Override public void onAvailable(android.net.Network n) { push(); }
            @Override public void onLost(android.net.Network n) { push(); }
            @Override public void onCapabilitiesChanged(android.net.Network n, android.net.NetworkCapabilities c) { push(); }
        };
        try {
            cm.registerDefaultNetworkCallback(netWatch);
            // A VPN (Tailscale) coming or going does not change the default network: watch it too.
            vpnWatch = new android.net.ConnectivityManager.NetworkCallback() {
                private void push() {
                    String json = Bridge.networkJson(MainActivity.this);
                    if (json.equals(lastNetJson)) return;
                    lastNetJson = json;
                    runOnUiThread(() -> { if (web != null) web.evaluateJavascript("window.n9OnNetwork&&window.n9OnNetwork(" + json + ")", null); });
                }
                @Override public void onAvailable(android.net.Network n) { push(); }
                @Override public void onLost(android.net.Network n) { push(); }
            };
            cm.registerNetworkCallback(new android.net.NetworkRequest.Builder()
                    .addTransportType(android.net.NetworkCapabilities.TRANSPORT_VPN)
                    .removeCapability(android.net.NetworkCapabilities.NET_CAPABILITY_NOT_VPN).build(), vpnWatch);
        } catch (RuntimeException e) {
            netWatch = null;
        }
    }

    /** Nexus: when the phone moves between networks (Wi-Fi, cellular), tell the server so the tunnel gets a new
     *  socket and handshake on the new path (POST /api/nexus/network); no rejoin. */
    private String nexusLastNet = "";
    private void nexusNetwork(String networkJson) {
        String t;
        try { t = new org.json.JSONObject(networkJson).optString("transport", "none"); } catch (Exception e) { return; }
        if (t.equals(nexusLastNet)) return;
        boolean first = nexusLastNet.isEmpty();
        nexusLastNet = t;
        if (first || t.equals("none")) return;
        final String what = t;
        new Thread(() -> {
            try {
                java.net.HttpURLConnection c = (java.net.HttpURLConnection) new java.net.URL("http://127.0.0.1:" + Engines.SERVER_PORT + "/api/nexus/network").openConnection();
                c.setRequestMethod("POST");
                c.setRequestProperty("Authorization", "Bearer " + Engines.get(MainActivity.this).token());
                c.setRequestProperty("Content-Type", "application/json");
                c.setConnectTimeout(1000);
                c.setReadTimeout(3000);
                c.setDoOutput(true);
                c.getOutputStream().write(("{\"what\":\"" + what + "\"}").getBytes(java.nio.charset.StandardCharsets.UTF_8));
                c.getResponseCode();
                c.disconnect();
            } catch (Exception ignored) {
            }
        }, "nexus-net").start();
    }

    @Override
    protected void onDestroy() {
        android.net.ConnectivityManager cm = (android.net.ConnectivityManager) getSystemService(CONNECTIVITY_SERVICE);
        for (android.net.ConnectivityManager.NetworkCallback cb : new android.net.ConnectivityManager.NetworkCallback[] {netWatch, vpnWatch}) {
            if (cb == null) continue;
            try {
                cm.unregisterNetworkCallback(cb);
            } catch (RuntimeException ignored) {
            }
        }
        // The user closed the app (swiped it away or pressed back out): stop the model and the
        // server so nothing runs in the background. A rotation or theme change keeps them.
        // With remote care on, the server and its service stay up so the home fleet can still
        // reach the phone; only the on-device model stops (it restarts on demand).
        if (isFinishing()) {
            if (Engines.remoteCareOn(this)) {
                Engines.get(this).stopLlm();
            } else {
                Engines.get(this).stopAll();
                stopService(new Intent(this, EngineService.class));
            }
        }
        super.onDestroy();
    }

    private final java.util.concurrent.atomic.AtomicBoolean starting = new java.util.concurrent.atomic.AtomicBoolean();

    /** Start the engines if needed and show the page. Safe to call again: one start at a time. */
    private void start() {
        if (!starting.compareAndSet(false, true)) return;
        new Thread(() -> {
            try {
                Engines e = Engines.get(this);
                e.startAll();
                if (!Engines.alive(Engines.SERVER_PORT, "/api/health")) {
                    throw new java.io.IOException("it did not answer within 60 s (see files/server.log)");
                }
                String url = HOME + "/?token=" + e.token();
                runOnUiThread(() -> web.loadUrl(url));
            } catch (Exception ex) {
                String msg = String.valueOf(ex.getMessage()).replace("<", "&lt;");
                runOnUiThread(() -> web.loadData("<body style='background:#0b1220;color:#fca5a5;font-family:sans-serif;padding:40px'>"
                        + "The NautiK9 server did not start: " + msg
                        + "<p>Switch away and back to NautiK9 to try again.</p></body>", "text/html", "utf-8"));
            } finally {
                starting.set(false);
            }
        }).start();
    }

    @Override
    protected void onResume() {
        super.onResume();
        WirelessDebug.visible = this;
        // Coming back to the app while it still shows the waiting or error screen (the first load
        // was lost, or the server was not up yet): try again instead of waiting forever.
        String u = web == null ? null : web.getUrl();
        if (u == null || !u.startsWith(HOME + "/")) start();
    }

    @Override
    protected void onPause() {
        if (WirelessDebug.visible == this) WirelessDebug.visible = null;
        super.onPause();
    }

    @Override
    public void onRequestPermissionsResult(int code, String[] perms, int[] results) {
        if (code == 3) {
            boolean granted = results.length > 0 && results[0] == PackageManager.PERMISSION_GRANTED;
            if (bridge != null) bridge.onVoicePermission(granted);
            return;
        }
        if (code == 2) {
            boolean granted = false;
            for (int r : results) granted |= r == PackageManager.PERMISSION_GRANTED;
            if (bridge != null) bridge.onLocationPermission(granted);
            return;
        }
        // Re-read the inbox now that the permission answer is in.
        if (web != null) web.evaluateJavascript("typeof loadSmsInbox==='function'&&loadSmsInbox(true)", null);
    }

    @Override
    public void onBackPressed() {
        if (web != null && web.canGoBack()) web.goBack();
        else super.onBackPressed();
    }
}
