package com.leeguoo.iphoneuse.hid;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.Service;
import android.bluetooth.*;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.pm.ServiceInfo;
import android.os.Build;
import android.os.IBinder;
import android.util.Log;
import java.io.*;
import java.net.*;
import java.util.concurrent.Executors;

// The phone as a Bluetooth keyboard + relative mouse for an iPhone (AssistiveTouch
// pointer). Commands arrive as text lines on 127.0.0.1:7777; the Mac reaches it
// with `adb forward tcp:<port> tcp:7777`. The protocol is shared with the ESP32
// firmware (firmware/esp32-hid) — see docs/hid-input.md. Every reply is one line
// starting with "ok" or "err".
public class HidService extends Service {
    static final String T = "iphoneuse-hid";
    static final String ACTION_REGISTER = "register";
    static final int PORT = 7777;
    static final String VERSION = "1";
    // Pointer pacing: every report of a move is one vector of length <= STEP,
    // stepMs apart. iOS accelerates by report speed, so a
    // constant speed keeps travel proportional to units. "pace" reports PACE_VERSION.
    static final int STEP = 20, PACE_VERSION = 3, HOME_REPORTS = 40;
    // Report interval. Bluetooth delivers reports per connection event, so at
    // 8 ms (the USB pace) they arrive in bursts and iOS accelerates unevenly:
    // 100 units went 0.11 or 0.185 of the screen at random. At 40 ms each report
    // arrives on its own and travel is linear (measured on an iPhone 13,
    // 2026-11-09: 20-unit reports, 0.325 of the width per 100 units, every time).
    // "interval MS" changes it for this session.
    static volatile int stepMs = 40;

    // Report 1: boot keyboard (modifiers, reserved, 6 keys).
    // Report 2: mouse (3 buttons, dx, dy, wheel), relative, -127..127.
    // Report 3: consumer control.
    static final byte[] DESCRIPTOR = {
        0x05,0x01,0x09,0x06,(byte)0xA1,0x01,(byte)0x85,0x01,
        0x05,0x07,0x19,(byte)0xE0,0x29,(byte)0xE7,0x15,0x00,0x25,0x01,0x75,0x01,(byte)0x95,0x08,(byte)0x81,0x02,
        (byte)0x95,0x01,0x75,0x08,(byte)0x81,0x01,
        (byte)0x95,0x06,0x75,0x08,0x15,0x00,0x25,0x65,0x05,0x07,0x19,0x00,0x29,0x65,(byte)0x81,0x00,
        (byte)0xC0,
        0x05,0x01,0x09,0x02,(byte)0xA1,0x01,(byte)0x85,0x02,0x09,0x01,(byte)0xA1,0x00,
        0x05,0x09,0x19,0x01,0x29,0x03,0x15,0x00,0x25,0x01,(byte)0x95,0x03,0x75,0x01,(byte)0x81,0x02,
        (byte)0x95,0x01,0x75,0x05,(byte)0x81,0x01,
        0x05,0x01,0x09,0x30,0x09,0x31,0x09,0x38,0x15,(byte)0x81,0x25,0x7F,0x75,0x08,(byte)0x95,0x03,(byte)0x81,0x06,
        (byte)0xC0,(byte)0xC0,
        // Report 3: consumer control, one 16-bit usage (AC Home 0x0223 = go to the Home Screen).
        0x05,0x0C,0x09,0x01,(byte)0xA1,0x01,(byte)0x85,0x03,0x15,0x00,0x26,(byte)0xFF,0x03,
        0x19,0x00,0x2A,(byte)0xFF,0x03,0x75,0x10,(byte)0x95,0x01,(byte)0x81,0x00,(byte)0xC0,
    };

    static volatile String state = "starting";
    static volatile boolean registered;
    static volatile BluetoothDevice host;
    static volatile int clients;
    static HidService self;

    BluetoothAdapter adapter;
    volatile BluetoothHidDevice hid;
    volatile boolean registering;
    int buttons;
    Thread server;

    static String describe() {
        BluetoothDevice h = host;
        return "registered: " + registered + "\nhost: " + (h == null ? "-" : h.getAddress())
            + "\nstate: " + state + "\nclients: " + clients + "\nport: " + PORT;
    }

    void log(String s) { Log.i(T, s); state = s; }

    SharedPreferences prefs() { return getSharedPreferences("hid", MODE_PRIVATE); }

    @Override public void onCreate() {
        super.onCreate();
        self = this;
        NotificationManager nm = getSystemService(NotificationManager.class);
        nm.createNotificationChannel(new NotificationChannel("hid", "HID bridge", NotificationManager.IMPORTANCE_LOW));
        Notification n = new Notification.Builder(this, "hid")
            .setContentTitle("iPhone Use HID")
            .setContentText("Bluetooth keyboard and mouse bridge")
            .setSmallIcon(android.R.drawable.stat_sys_data_bluetooth)
            .setOngoing(true).build();
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            startForeground(1, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE);
        } else {
            startForeground(1, n);
        }
        adapter = ((BluetoothManager) getSystemService(BLUETOOTH_SERVICE)).getAdapter();
        server = new Thread(this::serve, "hid-server");
        server.start();
        new Thread(this::keepAwake, "hid-keepalive").start();
    }

    @Override public int onStartCommand(Intent intent, int flags, int startId) {
        if (!registered) register();
        return START_STICKY;
    }

    void register() {
        if (registering) return;
        registering = true;
        adapter.getProfileProxy(this, new BluetoothProfile.ServiceListener() {
            public void onServiceConnected(int p, BluetoothProfile proxy) {
                hid = (BluetoothHidDevice) proxy;
                BluetoothHidDeviceAppSdpSettings sdp = new BluetoothHidDeviceAppSdpSettings(
                    "iPhone Use HID", "keyboard and mouse", "iphone-use", (byte) 0xC0, DESCRIPTOR);
                boolean ok = hid.registerApp(sdp, null, null, Executors.newSingleThreadExecutor(), callback);
                registering = false;
                log(ok ? "registering" : "register refused (open the app on screen and retry)");
            }
            public void onServiceDisconnected(int p) { hid = null; registered = false; registering = false; log("hid service gone"); }
        }, BluetoothProfile.HID_DEVICE);
    }

    final BluetoothHidDevice.Callback callback = new BluetoothHidDevice.Callback() {
        public void onAppStatusChanged(BluetoothDevice d, boolean reg) {
            registered = reg;
            log(reg ? "registered" : "unregistered");
            String last = prefs().getString("host", null);
            if (reg && host == null && last != null && hid != null) hid.connect(adapter.getRemoteDevice(last));
        }
        public void onConnectionStateChanged(BluetoothDevice d, int s) {
            if (s == BluetoothProfile.STATE_CONNECTED) {
                host = d;
                prefs().edit().putString("host", d.getAddress()).apply();
            } else if (s == BluetoothProfile.STATE_DISCONNECTED && d.equals(host)) {
                host = null;
            }
            log("host " + d.getAddress() + " state " + s);
        }
        public void onGetReport(BluetoothDevice d, byte type, byte id, int size) {
            hid.replyReport(d, type, id, new byte[id == 1 ? 8 : id == 2 ? 4 : 2]);
        }
        public void onSetReport(BluetoothDevice d, byte type, byte id, byte[] data) {
            hid.reportError(d, BluetoothHidDevice.ERROR_RSP_SUCCESS);
        }
    };

    boolean send(int id, byte[] r) {
        BluetoothDevice h = host;
        BluetoothHidDevice p = hid;
        return p != null && h != null && p.sendReport(h, id, r);
    }

    boolean mouse(int dx, int dy, int wheel) {
        return send(2, new byte[]{(byte) buttons, (byte) dx, (byte) dy, (byte) wheel});
    }

    static int clamp(int v, int lim) { return Math.max(-lim, Math.min(lim, v)); }

    // An idle Bluetooth link drops into sniff mode (long connection interval):
    // the first reports after a pause then queue and arrive as a burst, and iOS
    // accelerates the burst, so the same move went different distances. For a
    // while after each command, an empty mouse report every KEEPALIVE_MS keeps
    // the link active.
    static final int KEEPALIVE_MS = 30, KEEPALIVE_FOR_MS = 30000;
    volatile long lastCommand;

    void keepAwake() {
        while (true) {
            try {
                Thread.sleep(KEEPALIVE_MS);
                if (System.currentTimeMillis() - lastCommand < KEEPALIVE_FOR_MS) {
                    synchronized (LOCK) { mouse(0, 0, 0); }
                }
            } catch (Exception e) { Log.w(T, "keepalive " + e); }
        }
    }

    String handle(String line) throws Exception {
        lastCommand = System.currentTimeMillis();
        String[] a = line.trim().split("\\s+");
        switch (a[0]) {
            case "hello":
                return "ok iphone-use-hid " + VERSION + " android";
            case "status": {
                BluetoothDevice h = host;
                return "ok registered=" + (registered ? 1 : 0) + " host=" + (h == null ? "-" : h.getAddress())
                    + " bonded=" + adapter.getBondedDevices().size();
            }
            case "pair":
                return adapter.getRemoteDevice(a[1].toUpperCase()).createBond() ? "ok" : "err createBond refused";
            case "connect":
                if (hid == null) return "err hid service not ready";
                return hid.connect(adapter.getRemoteDevice(a[1].toUpperCase())) ? "ok" : "err connect refused";
            case "disconnect":
                return host != null && hid != null && hid.disconnect(host) ? "ok" : "err not connected";
            case "ping":
                return "ok";
            case "interval":
                stepMs = Math.max(2, Math.min(100, Integer.parseInt(a[1])));
                return "ok " + stepMs;
            case "pace":
                return "ok " + PACE_VERSION;
            case "home": {
                // Into the top-left corner: left first, then up along the left edge
                // (riding the top edge from the right can open Control Center).
                for (int i = 0; i < HOME_REPORTS; i++) { mouse(-127, 0, 0); Thread.sleep(2); }
                for (int i = 0; i < HOME_REPORTS; i++) { mouse(0, -127, 0); Thread.sleep(2); }
                return "ok";
            }
            case "move": {
                // move DX DY [SPEED]: reports of one vector, the rounding carried so the
                // sum is exact (see firmware/esp32-hid pace()).
                long dx = Long.parseLong(a[1]), dy = Long.parseLong(a[2]);
                int speed = a.length > 3 ? Math.max(1, Math.min(40, Integer.parseInt(a[3]))) : STEP;
                int interval = a.length > 4 ? Math.max(2, Math.min(100, Integer.parseInt(a[4]))) : stepMs;
                long n = (long) Math.ceil(Math.hypot(dx, dy) / speed);
                for (long i = 0; i < n; i++) {
                    int sx = (int) (Math.round((double) dx * (i + 1) / n) - Math.round((double) dx * i / n));
                    int sy = (int) (Math.round((double) dy * (i + 1) / n) - Math.round((double) dy * i / n));
                    if (!mouse(sx, sy, 0)) return "err send failed after " + i + " reports";
                    Thread.sleep(interval);
                }
                return "ok";
            }
            case "press":
                buttons |= 1;
                return mouse(0, 0, 0) ? "ok" : "err send failed";
            case "release":
                buttons = 0;
                return mouse(0, 0, 0) ? "ok" : "err send failed";
            case "click": {
                buttons |= 1;
                boolean ok = mouse(0, 0, 0);
                Thread.sleep(60);
                buttons = 0;
                return ok & mouse(0, 0, 0) ? "ok" : "err send failed";
            }
            case "scroll":
                return mouse(0, 0, clamp(Integer.parseInt(a[1]), 127)) ? "ok" : "err send failed";
            case "homescreen": {
                boolean ok = send(3, new byte[]{0x23, 0x02});
                Thread.sleep(40);
                return ok & send(3, new byte[]{0, 0}) ? "ok" : "err send failed";
            }
            case "consumer": {
                // consumer USAGE [HOLD_MS]: press one consumer-control usage;
                // HOLD_MS -1 leaves it down until "consumer 0".
                int usage = Integer.decode(a[1]) & 0x3FF;
                boolean ok = send(3, new byte[]{(byte) usage, (byte) (usage >> 8)});
                int hold = a.length > 2 ? Math.min(2000, Integer.parseInt(a[2])) : 40;
                if (usage == 0 || hold < 0) return ok ? "ok" : "err send failed";
                Thread.sleep(hold);
                return ok & send(3, new byte[]{0, 0}) ? "ok" : "err send failed";
            }
            case "buttons":
                buttons = Integer.parseInt(a[1]) & 7;
                return mouse(0, 0, 0) ? "ok" : "err send failed";
            case "wheel":
                return mouse(0, 0, clamp(Integer.parseInt(a[1]), 127)) ? "ok" : "err send failed";
            case "key": {
                // key MODS USAGE [HOLD_MS]: press and release one key.
                byte[] r = new byte[8];
                r[0] = (byte) Integer.parseInt(a[1]);
                r[2] = (byte) Integer.parseInt(a[2]);
                int hold = a.length > 3 ? Math.max(0, Math.min(2000, Integer.parseInt(a[3]))) : 20;
                boolean ok = send(1, r);
                Thread.sleep(hold);
                ok &= send(1, new byte[8]);
                return ok ? "ok" : "err send failed";
            }
            default:
                return "err unknown command";
        }
    }

    void serve() {
        try (ServerSocket ss = new ServerSocket(PORT, 4, InetAddress.getByName("127.0.0.1"))) {
            while (true) {
                Socket s = ss.accept();
                new Thread(() -> client(s), "hid-client").start();
            }
        } catch (Exception e) { log("server died " + e); }
    }

    // One command at a time across clients: reports must not interleave.
    static final Object LOCK = new Object();

    void client(Socket s) {
        clients++;
        try (Socket sock = s;
             BufferedReader in = new BufferedReader(new InputStreamReader(sock.getInputStream()));
             PrintWriter out = new PrintWriter(sock.getOutputStream(), true)) {
            String line;
            while ((line = in.readLine()) != null) {
                if (line.trim().isEmpty()) continue;
                String r;
                synchronized (LOCK) {
                    try { r = handle(line); } catch (Exception e) { r = "err " + e.getClass().getSimpleName() + ": " + e.getMessage(); }
                }
                out.println(r);
            }
        } catch (Exception e) { Log.w(T, "client " + e); }
        finally { clients--; }
    }

    @Override public IBinder onBind(Intent i) { return null; }
}
