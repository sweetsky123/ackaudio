import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.kotlin.compose)
}

android {
    namespace = "com.sweetsky.ackaudio"
    // AndroidX 1.20 起要求 API 37，使用最新的 37.2 平台。
    compileSdk {
        version = release(37) {
            minorApiLevel = 2
        }
    }
    buildToolsVersion = "37.0.0"
    ndkVersion = "30.0.16248370"

    defaultConfig {
        applicationId = "com.sweetsky.ackaudio"
        minSdk = 26
        targetSdk = 37
        versionCode = 2
        versionName = "0.2.0-beta.1"
    }

    // 每个 APK 只包含一个 ABI，避免把三份 .so 打进同一个包。
    splits {
        abi {
            isEnable = true
            reset()
            include("arm64-v8a", "armeabi-v7a", "x86_64")
            isUniversalApk = false
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro",
            )
            // 没有配置正式签名时用调试证书，保证 CI 产物可以直接安装。
            signingConfig = signingConfigs.getByName("debug")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    buildFeatures {
        compose = true
    }

    packaging {
        resources {
            excludes += "/META-INF/{AL2.0,LGPL2.1}"
        }
    }
}

kotlin {
    compilerOptions {
        jvmTarget.set(JvmTarget.JVM_17)
    }
}

dependencies {
    implementation(libs.androidx.core.ktx)
    implementation(libs.androidx.activity.compose)
    implementation(libs.androidx.lifecycle.runtime.compose)
    implementation(libs.kotlinx.coroutines.android)
    implementation(platform(libs.androidx.compose.bom))
    implementation(libs.androidx.compose.ui)
    implementation(libs.androidx.compose.ui.graphics)
    implementation(libs.androidx.compose.ui.tooling.preview)
    implementation(libs.androidx.compose.material3)
    debugImplementation(libs.androidx.compose.ui.tooling)
}

val repoRoot = rootProject.projectDir.parentFile
val jniLibsDir = layout.projectDirectory.dir("src/main/jniLibs")

val cargoBuildRust = tasks.register<Exec>("cargoBuildRust") {
    group = "build"
    description = "用 cargo-ndk 编译 Android Rust 接收库"
    workingDir = repoRoot
    inputs.dir(repoRoot.resolve("ackaudio-receiver/src"))
    inputs.dir(repoRoot.resolve("ackaudio-proto/src"))
    inputs.file(repoRoot.resolve("ackaudio-receiver/Cargo.toml"))
    inputs.file(repoRoot.resolve("ackaudio-proto/Cargo.toml"))
    inputs.file(repoRoot.resolve("Cargo.toml"))
    inputs.file(repoRoot.resolve("Cargo.lock"))
    outputs.dir(jniLibsDir)
    commandLine(
        "cargo",
        "ndk",
        "-P",
        "26",
        "-t",
        "arm64-v8a",
        "-t",
        "armeabi-v7a",
        "-t",
        "x86_64",
        "-o",
        jniLibsDir.asFile.absolutePath,
        "build",
        "--release",
        "-p",
        "ackaudio-receiver",
    )
}

tasks.matching { it.name == "preBuild" }.configureEach {
    dependsOn(cargoBuildRust)
}
