package com.leeguoo.iphoneuse.hid;

import android.app.Activity;
import android.content.Intent;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.view.WindowManager;
import android.widget.TextView;

// Starts HidService and shows its state. Android registers a HID device app only
// while the caller is in the foreground, so the service registers while this
// activity is visible; after that the screen may go off.
public class MainActivity extends Activity {
    TextView tv;
    final Handler h = new Handler(Looper.getMainLooper());

    @Override protected void onCreate(Bundle b) {
        super.onCreate(b);
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        tv = new TextView(this);
        tv.setTextSize(18);
        tv.setPadding(40, 120, 40, 40);
        setContentView(tv);
    }

    @Override protected void onResume() {
        super.onResume();
        startForegroundService(new Intent(this, HidService.class).setAction(HidService.ACTION_REGISTER));
        h.post(tick);
    }

    @Override protected void onPause() { super.onPause(); h.removeCallbacks(tick); }

    final Runnable tick = new Runnable() {
        public void run() {
            tv.setText("iPhone Use HID\n\n" + HidService.describe());
            h.postDelayed(this, 1000);
        }
    };
}
