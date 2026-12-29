use std::env;

use ureq::{Agent, Proxy};

// The only test in this file, since it changes the environment of the process.
#[test]
fn cgi_ignores_proxy_env() {
    const VARS: &[&str] = &[
        "ALL_PROXY",
        "all_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ];

    // SAFETY: No other thread uses the environment.
    unsafe {
        env::remove_var("REQUEST_METHOD");
        for var in VARS {
            env::remove_var(var);
        }
    }

    for var in VARS {
        unsafe { env::set_var(var, "http://proxy.test:8080") };
        assert!(Proxy::try_from_env().is_some(), "{var} outside CGI");

        unsafe { env::set_var("REQUEST_METHOD", "GET") };
        assert!(Proxy::try_from_env().is_none(), "{var} in CGI");
        assert!(Agent::new_with_defaults().config().proxy().is_none());

        unsafe {
            env::remove_var("REQUEST_METHOD");
            env::remove_var(var);
        }
    }
}
