package com.festeraeb.nautik9;

import android.app.Activity;
import android.content.Intent;
import android.graphics.Color;
import android.net.Uri;
import android.os.Bundle;
import android.view.Gravity;
import android.widget.Button;
import android.widget.LinearLayout;
import android.widget.TextView;

/** The screen over the lock screen while the search alarm sounds: one big button. */
public class AlarmActivity extends Activity {
    @Override
    protected void onCreate(Bundle b) {
        super.onCreate(b);
        setShowWhenLocked(true);
        setTurnScreenOn(true);
        show(getIntent());
    }

    @Override
    protected void onNewIntent(Intent i) {
        super.onNewIntent(i);
        setIntent(i);
        show(i);
    }

    private void show(Intent i) {
        String id = i.getStringExtra("case");
        boolean test = i.getBooleanExtra("test", false);
        LinearLayout l = new LinearLayout(this);
        l.setOrientation(LinearLayout.VERTICAL);
        l.setGravity(Gravity.CENTER);
        l.setPadding(48, 48, 48, 48);
        l.setBackgroundColor(Color.rgb(120, 10, 10));
        l.addView(text(test ? "TEST" : "CESARops activated", 34));
        l.addView(text(i.getStringExtra("kind"), 24));
        Button stop = new Button(this);
        stop.setText("I'M AWAKE\nstop the alarm");
        stop.setTextSize(28);
        stop.setMinHeight(500);
        l.addView(stop, new LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT));
        stop.setOnClickListener(v -> {
            SarAlarm.answer(this, id);
            if (!test) {
                Intent open = new Intent(Intent.ACTION_VIEW, Uri.parse(Home.CASE_URL + Uri.encode(id)));
                try { startActivity(open); } catch (RuntimeException ignored) { }
            }
            finishAndRemoveTask();
        });
        setContentView(l);
    }

    private TextView text(String s, int size) {
        TextView t = new TextView(this);
        t.setText(s);
        t.setTextSize(size);
        t.setTextColor(Color.WHITE);
        t.setGravity(Gravity.CENTER);
        t.setPadding(0, 0, 0, 48);
        return t;
    }
}
