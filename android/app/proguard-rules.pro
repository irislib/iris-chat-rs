# Keep stack trace line numbers readable in crash reports.
-keepattributes SourceFile,LineNumberTable

# JNA (used by UniFFI Kotlin bindings; jna-5.12.0.aar ships no consumer rules).
-dontwarn java.awt.**
-keep class com.sun.jna.** { *; }
-keep class * implements com.sun.jna.** { *; }
-keepclassmembers class * extends com.sun.jna.Structure {
    public <fields>;
    public <init>(...);
}

# UniFFI Kotlin bindings (package_name = "to.iris.chat.rust" in core/uniffi.toml)
# call into libiris_chat_core.so via JNA and receive Rust callbacks via JNA
# Callback interfaces and Structure.ByValue subclasses.
-keep class to.iris.chat.rust.** { *; }

# WebRTC native JNI bindings look up Java classes and methods via @CalledByNative
# and bootstrap JNI via jni_zero (org.jni_zero.JniZero) inside JNI_OnLoad.
-dontwarn org.jni_zero.JniZeroJni
-keep class org.webrtc.** { *; }
-keep class org.jni_zero.** { *; }
-keep class org.chromium.** { *; }
