register_hook("request", "transform", `
    if request.header("X-Request-ID") == "" {
        request.set_header("X-Request-ID", sha256(request.method + " " + request.url + sha256(request.body)));
    }
`);
