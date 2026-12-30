package com.nttcom.moqwasm

import com.nttcom.moqwasm.ffi.MoqException as FfiMoqException

import android.app.Application
import android.content.Context

/** The library's application context, stored by its init ContentProvider. */
internal object MoqContext {
    @Volatile
    private var application: Context? = null

    fun initialize(context: Context) {
        application = context.applicationContext
        (context.applicationContext as? Application)?.registerActivityLifecycleCallbacks(AppForeground)
    }

    fun require(): Context = application ?: throw FfiMoqException.Other(
        "com.nttcom.moqwasm.internal.MoqInitProvider did not run",
    )
}