package com.nttcom.moqwasm

import android.app.Activity
import android.app.Application
import android.os.Bundle
import java.util.concurrent.CopyOnWriteArraySet

/**
 * Whether the app has a started Activity. It is in the foreground until its
 * last Activity stops, so a process without Activities counts as foreground.
 * Registered before the app's first Activity; changed on the main thread.
 */
internal object AppForeground : Application.ActivityLifecycleCallbacks {
    private var started = 0

    @Volatile
    var isForeground = true
        private set
    private val listeners = CopyOnWriteArraySet<(Boolean) -> Unit>()

    /** Calls [listener] with the current value and then with every change. */
    @Synchronized
    fun observe(listener: (Boolean) -> Unit) {
        listeners.add(listener)
        listener(isForeground)
    }

    fun stopObserving(listener: (Boolean) -> Unit) {
        listeners.remove(listener)
    }

    @Synchronized
    private fun set(value: Boolean) {
        if (isForeground == value) return
        isForeground = value
        listeners.forEach { it(value) }
    }

    override fun onActivityStarted(activity: Activity) {
        started++
        set(true)
    }

    override fun onActivityStopped(activity: Activity) {
        // A configuration change stops and starts the Activity: not the background.
        if (--started == 0 && !activity.isChangingConfigurations) set(false)
    }

    override fun onActivityCreated(activity: Activity, savedInstanceState: Bundle?) {}
    override fun onActivityResumed(activity: Activity) {}
    override fun onActivityPaused(activity: Activity) {}
    override fun onActivitySaveInstanceState(activity: Activity, outState: Bundle) {}
    override fun onActivityDestroyed(activity: Activity) {}
}
