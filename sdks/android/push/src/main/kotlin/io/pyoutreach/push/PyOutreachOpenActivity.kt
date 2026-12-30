package io.pyoutreach.push

import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.Intent
import android.net.Uri
import android.os.Bundle

/** Runs when a notification is tapped: reports the click, opens the link. */
class PyOutreachOpenActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        intent.getStringExtra("receipt")?.let { receipt ->
            val app = applicationContext
            PyOutreachPush.background.execute { PyOutreachPush.report(app, receipt, "clicked") }
        }
        val link = intent.getStringExtra("link")?.takeIf { it.isNotEmpty() }?.let(Uri::parse)
        val view = link?.let { Intent(Intent.ACTION_VIEW, it) }
        // This app first. Elsewhere only web pages: the link came over the network.
        val opened = view != null &&
            (tryStart(Intent(view).setPackage(packageName)) || (link.scheme == "https" && tryStart(view)))
        if (!opened) packageManager.getLaunchIntentForPackage(packageName)?.let(::tryStart)
        finish()
    }

    private fun tryStart(intent: Intent): Boolean = try {
        startActivity(intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
        true
    } catch (e: ActivityNotFoundException) {
        false
    }
}
