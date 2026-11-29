# JNI entry points and callbacks called from native code.
-keep class io.github.blaiserideout.inkwire.NativeBridge { *; }
-keepclasseswithmembernames class * { native <methods>; }
