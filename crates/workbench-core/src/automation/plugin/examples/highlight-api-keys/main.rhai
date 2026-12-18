register_command("Check for API key", "analyze", `
    if request.header("X-API-Key") != "" || request.query("api_key") != "" {
        [#{text: "Request contains an API key", color: "orange"}]
    } else {
        []
    }
`);
