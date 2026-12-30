package com.nttcom.moqwasm.example

import android.app.Activity
import android.content.Intent
import android.content.pm.ApplicationInfo
import android.os.Bundle
import android.text.InputType
import android.widget.CheckBox
import android.widget.EditText
import android.widget.ScrollView
import android.widget.TextView

/**
 * The start form. In a debug build a script may drive the app: the Intent
 * extras `url`, `namespace`, `room`, `token` and `insecure` fill the form, and
 * `screen` (`watch`, `publish` or `call`) opens a screen. In a release build any
 * other app could use them to send the saved token or the camera elsewhere.
 */
class MainActivity : Activity() {
    private lateinit var url: EditText
    private lateinit var namespace: EditText
    private lateinit var room: EditText
    private lateinit var token: EditText
    private lateinit var insecure: CheckBox

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val saved = getPreferences(MODE_PRIVATE)
        val debuggable = applicationInfo.flags and ApplicationInfo.FLAG_DEBUGGABLE != 0
        val script = if (debuggable) intent else Intent()
        fun value(key: String, default: String = "") =
            script.getStringExtra(key) ?: saved.getString(key, null) ?: default

        val form = column()
        fun field(label: String, text: String, hint: String, type: Int): EditText {
            form.addView(TextView(this).apply { this.text = label })
            return EditText(this).apply {
                inputType = InputType.TYPE_CLASS_TEXT or type
                this.hint = hint
                setText(text)
                form.addView(this)
            }
        }
        val plain = InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
        url = field("Relay URL", value("url"), "moqt://host:4433", InputType.TYPE_TEXT_VARIATION_URI)
        namespace = field("Namespace", value("namespace", "anon/live"), "Watch, Publish", plain)
        room = field("Room", value("room", "anon/room"), "Call", plain)
        token = field("Token", value("token"), "optional", InputType.TYPE_TEXT_VARIATION_PASSWORD)
        insecure = CheckBox(this).apply {
            text = "Allow self-signed certificate"
            isChecked = script.getBooleanExtra("insecure", saved.getBoolean("insecure", false))
            form.addView(this)
        }
        form.addView(button("Watch") { open(WatchActivity::class.java) })
        form.addView(button("Publish") { open(PublishActivity::class.java) })
        form.addView(button("Call") { open(CallActivity::class.java) })
        setContentView(
            ScrollView(this).apply {
                fitsSystemWindows = true
                addView(form)
            },
        )

        if (savedInstanceState == null) {
            when (script.getStringExtra("screen")) {
                "watch" -> open(WatchActivity::class.java)
                "publish" -> open(PublishActivity::class.java)
                "call" -> open(CallActivity::class.java)
            }
        }
    }

    private fun open(screen: Class<out ScreenActivity>) {
        val values = mapOf(
            "url" to url.text.toString().trim(),
            "namespace" to namespace.text.toString().trim(),
            "room" to room.text.toString().trim(),
            "token" to token.text.toString().trim(),
        )
        val intent = Intent(this, screen).putExtra("insecure", insecure.isChecked)
        val editor = getPreferences(MODE_PRIVATE).edit().putBoolean("insecure", insecure.isChecked)
        values.forEach { (key, value) ->
            intent.putExtra(key, value)
            editor.putString(key, value)
        }
        editor.apply()
        startActivity(intent)
    }
}
