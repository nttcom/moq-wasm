# JNA reaches into its own classes and the generated bindings by reflection.
-keep class com.sun.jna.** { *; }
# JNA reads annotations such as Structure.FieldOrder at run time.
-keepattributes RuntimeVisibleAnnotations
-dontwarn com.sun.jna.**
-keep class com.nttcom.moqwasm.ffi.** { *; }
# JNI calls into NativeInit and the verifier by name.
-keep class com.nttcom.moqwasm.internal.NativeInit { *; }
-keep, includedescriptorclasses class org.rustls.platformverifier.** { *; }
