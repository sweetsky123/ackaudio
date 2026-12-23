# JNI 按类名和方法名查找接收函数，不能被混淆或裁剪。
-keep class com.sweetsky.ackaudio.NativeReceiver { *; }
-keepclasseswithmembernames,includedescriptorclasses class * {
    native <methods>;
}
