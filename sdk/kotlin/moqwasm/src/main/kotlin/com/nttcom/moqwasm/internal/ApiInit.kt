package com.nttcom.moqwasm.internal

import android.content.Context
import com.nttcom.moqwasm.MoqContext

/**
 * The JNI entry point for the OS certificate verifier on Android. Called by
 * the library's init ContentProvider with the application context.
 */
object NativeInit {
    external fun init(context: Context)

    internal fun initialize(context: Context) {
        System.loadLibrary("moq_wasm_mobile")
        init(context.applicationContext)
        MoqContext.initialize(context)
    }
}
