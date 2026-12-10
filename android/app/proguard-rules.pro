# JNI entry points and callbacks called from native code.
-keep class io.github.blaiserideout.inkwire.NativeBridge { *; }
-keepclasseswithmembernames class * { native <methods>; }
# Started by Shizuku by class name in its own process.
-keep class io.github.blaiserideout.inkwire.RawTouchService { *; }
