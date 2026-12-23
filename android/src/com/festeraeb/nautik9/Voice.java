package com.festeraeb.nautik9;

import android.app.Activity;
import android.content.Intent;
import android.os.Build;
import android.os.Bundle;
import android.speech.RecognitionListener;
import android.speech.RecognizerIntent;
import android.speech.SpeechRecognizer;
import android.speech.tts.TextToSpeech;
import android.speech.tts.UtteranceProgressListener;
import android.webkit.WebView;

import org.json.JSONException;
import org.json.JSONObject;

import java.util.ArrayList;
import java.util.Locale;

/**
 * Voice to text for the page (the WebView has no Web Speech recognition). Uses Android's own
 * SpeechRecognizer, on-device when the phone has an on-device recognizer (Android 13+:
 * createOnDeviceSpeechRecognizer; older: EXTRA_PREFER_OFFLINE). Text goes back to the page as
 * window.n9OnVoice({id, text, final, error?, on_device}). Audio never leaves the phone when the
 * on-device recognizer is used; with the fallback the phone's speech service decides.
 * All SpeechRecognizer calls run on the main thread, as Android requires.
 */
final class Voice {
    private final Activity act;
    private WebView web;
    private SpeechRecognizer rec;
    private TextToSpeech tts;
    private boolean ttsReady = false;
    private String pendingTtsId = null, pendingTtsText = null, pendingTtsLang = null;
    private float pendingTtsRate = 1.0f, pendingTtsPitch = 1.0f;
    private String id = "";
    private boolean onDevice = false;
    private String lang = "";
    private String heard = "";   // the words so far in this turn (the last partial result)

    Voice(Activity act) {
        this.act = act;
        act.runOnUiThread(this::initTts);
    }

    private void initTts() {
        if (tts != null) return;
        try {
            tts = new TextToSpeech(act.getApplicationContext(), status -> {
                ttsReady = (status == TextToSpeech.SUCCESS);
                if (ttsReady && tts != null) {
                    tts.setOnUtteranceProgressListener(new UtteranceProgressListener() {
                        @Override public void onStart(String uid) { sendTts(uid, "start", null); }
                        @Override public void onDone(String uid) { sendTts(uid, "done", null); }
                        @Override public void onError(String uid) { sendTts(uid, "error", "tts error"); }
                    });
                    if (pendingTtsText != null) {
                        String pid = pendingTtsId, pt = pendingTtsText, pl = pendingTtsLang;
                        float pr = pendingTtsRate, pp = pendingTtsPitch;
                        pendingTtsId = null; pendingTtsText = null; pendingTtsLang = null;
                        speakNow(pid, pt, pr, pp, pl);
                    }
                }
            });
        } catch (RuntimeException ignored) {
            ttsReady = false;
        }
    }

    boolean ttsAvailable() {
        return tts != null;
    }

    void ttsSpeak(String reqId, String text, float rate, float pitch, String langTag) {
        act.runOnUiThread(() -> {
            if (text == null || text.trim().isEmpty()) { sendTts(reqId, "done", null); return; }
            if (tts == null) initTts();
            if (!ttsReady) {
                pendingTtsId = reqId; pendingTtsText = text; pendingTtsRate = rate; pendingTtsPitch = pitch; pendingTtsLang = langTag;
                return;
            }
            speakNow(reqId, text, rate, pitch, langTag);
        });
    }

    private void speakNow(String reqId, String text, float rate, float pitch, String langTag) {
        if (tts == null || !ttsReady) { sendTts(reqId, "error", "tts not ready"); return; }
        try {
            Locale loc = Locale.forLanguageTag(fullTag(langTag));
            tts.setLanguage(loc);
            tts.setSpeechRate(Math.max(0.5f, Math.min(2.0f, rate)));
            tts.setPitch(Math.max(0.5f, Math.min(2.0f, pitch)));
            Bundle params = new Bundle();
            String uid = (reqId != null && !reqId.isEmpty()) ? reqId : ("tts-" + System.currentTimeMillis());
            tts.speak(text, TextToSpeech.QUEUE_FLUSH, params, uid);
        } catch (RuntimeException e) {
            sendTts(reqId, "error", e.getMessage());
        }
    }

    void ttsStop() {
        act.runOnUiThread(() -> {
            pendingTtsText = null;
            if (tts != null) { try { tts.stop(); } catch (RuntimeException ignored) {} }
        });
    }

    private void sendTts(String uid, String event, String err) {
        JSONObject o = new JSONObject();
        try {
            o.put("id", uid == null ? "" : uid);
            o.put("event", event);
            if (err != null) o.put("error", err);
        } catch (JSONException ignored) {}
        final String js = "window.n9OnTts&&window.n9OnTts(" + o + ")";
        if (web != null) web.post(() -> web.evaluateJavascript(js, null));
    }

    void attach(WebView web) {
        this.web = web;
    }

    boolean available() {
        return SpeechRecognizer.isRecognitionAvailable(act)
                || (Build.VERSION.SDK_INT >= 31 && SpeechRecognizer.isOnDeviceRecognitionAvailable(act));
    }

    void start(String fieldId, String lang) {
        act.runOnUiThread(() -> begin(fieldId == null ? "" : fieldId, fullTag(lang), false));
    }

    /**
     * A full language tag. The on-device recognizer refuses a bare "en" ("this language is not
     * available", seen on the S25 Ultra 2026-12-01) and accepts "en-US", so a tag without a region
     * takes the phone's own region when the languages match, else the phone's locale.
     */
    static String fullTag(String lang) {
        Locale def = Locale.getDefault();
        if (lang == null || lang.trim().isEmpty()) return def.toLanguageTag();
        Locale want = Locale.forLanguageTag(lang.trim().replace('_', '-'));
        if (!want.getCountry().isEmpty()) return want.toLanguageTag();
        if (want.getLanguage().equals(def.getLanguage()) && !def.getCountry().isEmpty()) return def.toLanguageTag();
        return want.getLanguage().isEmpty() ? def.toLanguageTag() : want.toLanguageTag();
    }

    // forceSystem: skip the on-device recognizer (used once when it refuses the language).
    private void begin(String fid, String lang, boolean forceSystem) {
        stopNow();
        id = fid;
        this.lang = lang;
        heard = "";
        try {
            if (!forceSystem && Build.VERSION.SDK_INT >= 33 && SpeechRecognizer.isOnDeviceRecognitionAvailable(act)) {
                rec = SpeechRecognizer.createOnDeviceSpeechRecognizer(act);
                onDevice = true;
            } else {
                rec = SpeechRecognizer.createSpeechRecognizer(act);
                onDevice = false;
            }
        } catch (RuntimeException e) {
            send(id, "", true, "no speech recognizer: " + e.getMessage());
            return;
        }
        rec.setRecognitionListener(new Listener());
        Intent i = new Intent(RecognizerIntent.ACTION_RECOGNIZE_SPEECH);
        i.putExtra(RecognizerIntent.EXTRA_LANGUAGE_MODEL, RecognizerIntent.LANGUAGE_MODEL_FREE_FORM);
        i.putExtra(RecognizerIntent.EXTRA_PARTIAL_RESULTS, true);
        i.putExtra(RecognizerIntent.EXTRA_PREFER_OFFLINE, true);
        i.putExtra(RecognizerIntent.EXTRA_MAX_RESULTS, 1);
        if (lang != null && !lang.isEmpty()) i.putExtra(RecognizerIntent.EXTRA_LANGUAGE, lang);
        try {
            rec.startListening(i);
        } catch (RuntimeException e) {
            send(id, "", true, "could not start listening: " + e.getMessage());
        }
    }

    void stop() {
        act.runOnUiThread(() -> {
            if (rec != null) rec.stopListening();
        });
    }

    private void stopNow() {
        if (rec != null) {
            try {
                rec.cancel();
                rec.destroy();
            } catch (RuntimeException ignored) {
            }
            rec = null;
        }
    }

    private void send(String fid, String text, boolean fin, String err) {
        JSONObject o = new JSONObject();
        try {
            o.put("id", fid);
            o.put("text", text);
            o.put("final", fin);
            o.put("on_device", onDevice);
            if (err != null) o.put("error", err);
        } catch (JSONException ignored) {
        }
        final String js = "window.n9OnVoice&&window.n9OnVoice(" + o + ")";
        if (web != null) web.post(() -> web.evaluateJavascript(js, null));
    }

    private static String first(Bundle b) {
        ArrayList<String> r = b == null ? null : b.getStringArrayList(SpeechRecognizer.RESULTS_RECOGNITION);
        return r == null || r.isEmpty() ? "" : r.get(0);
    }

    private static String errorText(int e) {
        switch (e) {
            case SpeechRecognizer.ERROR_NO_MATCH: return "nothing was recognised";
            case SpeechRecognizer.ERROR_SPEECH_TIMEOUT: return "no speech heard";
            case SpeechRecognizer.ERROR_AUDIO: return "microphone error";
            case SpeechRecognizer.ERROR_INSUFFICIENT_PERMISSIONS: return "microphone permission was refused";
            case SpeechRecognizer.ERROR_NETWORK:
            case SpeechRecognizer.ERROR_NETWORK_TIMEOUT: return "the speech service needs the network (no on-device recognizer for this language)";
            case SpeechRecognizer.ERROR_RECOGNIZER_BUSY: return "the recognizer is busy";
            case SpeechRecognizer.ERROR_LANGUAGE_NOT_SUPPORTED:
            case SpeechRecognizer.ERROR_LANGUAGE_UNAVAILABLE: return "this language is not available for speech on this phone";
            default: return "speech error " + e;
        }
    }

    private final class Listener implements RecognitionListener {
        @Override public void onReadyForSpeech(Bundle b) { send(id, "", false, null); }
        @Override public void onBeginningOfSpeech() { }
        @Override public void onRmsChanged(float v) { }
        @Override public void onBufferReceived(byte[] b) { }
        @Override public void onEndOfSpeech() { }
        @Override public void onError(int e) {
            // The on-device recognizer may lack this language (no pack): try the phone's regular
            // speech service once before telling the page.
            if (onDevice && (e == SpeechRecognizer.ERROR_LANGUAGE_NOT_SUPPORTED || e == SpeechRecognizer.ERROR_LANGUAGE_UNAVAILABLE)) {
                final String fid = id, l = lang;
                act.runOnUiThread(() -> begin(fid, l, true));
                return;
            }
            // The recognizer can give the whole sentence in parts and then close with "no match" (S25 Ultra,
            // 2026-12-23). Words that were heard are the answer, whatever it says at the end.
            if (!heard.isEmpty()) send(id, heard, true, null);
            else send(id, "", true, errorText(e));
            stopNow();
        }
        @Override public void onResults(Bundle b) { String t = first(b); send(id, t.isEmpty() ? heard : t, true, null); stopNow(); }
        @Override public void onPartialResults(Bundle b) { String t = first(b); if (!t.isEmpty()) { heard = t; send(id, t, false, null); } }
        @Override public void onEvent(int t, Bundle b) { }
    }
}
