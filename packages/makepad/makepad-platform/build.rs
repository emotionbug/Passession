use std::env;
use std::fs::File;
use std::path::Path;
use std::io::prelude::*;

fn target_tool(name: &str, target: &str, default: &str) -> std::ffi::OsString {
    let keys = [
        format!("{name}_{target}"),
        format!("{name}_{}", target.replace('-', "_")),
        format!("TARGET_{name}"),
        name.to_owned(),
    ];
    for key in &keys {
        println!("cargo:rerun-if-env-changed={key}");
    }
    keys.iter()
        .find_map(env::var_os)
        .unwrap_or_else(|| default.into())
}

fn main() {
    // write a path to makepad platform into our output dir
    let out_dir = env::var("OUT_DIR").unwrap();
    let path = Path::new(&out_dir).parent().unwrap().parent().unwrap().parent().unwrap();
    let cwd = std::env::current_dir().unwrap();
    let mut file = File::create(path.join("makepad-platform.path")).unwrap();
    file.write_all(&format!("{}", cwd.display()).as_bytes()).unwrap();
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap();
    let target = env::var("TARGET").unwrap();
    println!("cargo:rustc-check-cfg=cfg(apple_bundle,apple_sim,lines, use_gles_3, linux_direct,quest,no_android_choreographer,ohos_sim,use_unstable_unix_socket_ancillary_data_2021)");
    println!("cargo:rerun-if-env-changed=MAKEPAD");
    println!("cargo:rerun-if-env-changed=MAKEPAD_PACKAGE_DIR");

    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("ohos") {
        // The N-API module is the host's libentry.so, not libmakepad_platform.so.
        println!("cargo:rerun-if-env-changed=NAPI_BUILD_TARGET_NAME");
        let name = env::var("NAPI_BUILD_TARGET_NAME").unwrap_or_else(|_| "entry".into());
        println!("cargo:rustc-env=NAPI_BUILD_TARGET_NAME={name}");
    }
    
    if let Ok(configs) = env::var("MAKEPAD"){
        for config in configs.split(['+', ',']){
            match config{
                "lines"=>println!("cargo:rustc-cfg=lines"), 
                "linux_direct"=>println!("cargo:rustc-cfg=linux_direct"), 
                "no_android_choreographer"=>println!("cargo:rustc-cfg=no_android_choreographer"), 
                "quest"=>{
                    println!("cargo:rustc-cfg=quest"); 
                    println!("cargo:rustc-cfg=use_gles_3"); 
                },
                "apple_bundle"=>println!("cargo:rustc-cfg=apple_bundle"), 
                "ohos_sim"=>println!("cargo:rustc-cfg=ohos_sim"),
                "use_gles_3"=>println!("cargo:rustc-cfg=use_gles_3"), 
                _=>{}
            }
        }
    }
    
    match target_os.as_str(){
        "macos"=>{
            use std::process::Command;
            let out_dir = env::var("OUT_DIR").unwrap();
            let clang = target_tool("CC", &target, "clang");
            let ar = target_tool("AR", &target, "ar");
            if !Command::new(clang).args(&["src/os/apple/metal_xpc.m", "-c", "-o"])
                .arg(&format!("{}/metal_xpc.o", out_dir))
                .status().unwrap().success() {
                panic!("CLANG FAILED");
            };
            
            if !Command::new(ar).args(&["crus", "libmetal_xpc.a", "metal_xpc.o"])
                .current_dir(&Path::new(&out_dir))
                .status().unwrap().success() {
                panic!("AR FAILED"); 
            };
            
            println!("cargo:rustc-link-search=native={}", out_dir);
            println!("cargo:rustc-link-lib=static=metal_xpc");
            println!("cargo:rerun-if-changed=src/os/apple/metal_xpc.m");
        }
        "ios"=>{
            if target == "aarch64-apple-ios-sim"{
                println!("cargo:rustc-cfg=apple_sim"); 
                //println!("cargo:rustc-cfg=apple_bundle"); 
            }
        }
        "tvos"=>{
            if target == "aarch64-apple-tvos-sim"{
                println!("cargo:rustc-cfg=apple_sim"); 
                //println!("cargo:rustc-cfg=apple_bundle"); 
            }
            println!("cargo:rustc-link-lib=framework=MetalKit");
        }
        _=>()
    }
}