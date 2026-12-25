-- Runs the Hyprland Lua snippet written by install-integration.sh against a
-- fake `hl`. Usage, from hyprland-converter-gui/: lua tests/hyprland_gestures.lua

local ALT, TAB, KEY_A, SHIFT = 64, 23, 38, 50

local function read_snippet()
    local f = assert(io.open("install-integration.sh", "r"))
    local lines, inside = {}, false
    for line in f:lines() do
        if inside then
            if line == "EOF" then
                break
            end
            lines[#lines + 1] = line
        elseif line == 'cat > "$SNIPPET" <<EOF' then
            inside = true
        end
    end
    f:close()
    assert(#lines > 0, "snippet not found in install-integration.sh")
    local text = table.concat(lines, "\n") .. "\n"
    text = text:gsub("%$RUN", "converter")
    -- A literal "$" is fine (the window rule regex ends in "$)"); a shell
    -- expansion is not.
    assert(not text:find("%$[%w_{(]"), "snippet still has a shell expansion")
    assert(not text:find("[`\\]"), "snippet still has a backtick or backslash")
    return text
end

local SNIPPET = read_snippet()

-- opts: key_event (default true), drop_alt_release_bind, alt_code, windows (what
-- hl.get_windows finds, whatever the filter), get_windows (false: not there)
local function new_env(opts)
    opts = opts or {}
    local alt_code = opts.alt_code or ALT
    local env = { now = 0, execs = {}, binds = {}, handlers = {}, timers = {}, down = {}, on_names = {} }
    local hl = {}
    function hl.window_rule() end
    function hl.on(name, fn)
        env.on_names[#env.on_names + 1] = name
        env.handlers[name] = fn
    end
    function hl.bind(keys, fn, o)
        env.binds[#env.binds + 1] = { keys = keys, fn = fn, o = o or {} }
    end
    function hl.exec_cmd(cmd)
        env.execs[#env.execs + 1] = cmd
    end
    function hl.timer(fn, o)
        local t = { fn = fn, at = env.now + o.timeout, enabled = true }
        function t:set_enabled(e)
            self.enabled = e
        end
        env.timers[#env.timers + 1] = t
        return t
    end
    env.windows = opts.windows or {}
    if opts.get_windows ~= false then
        -- Like Hyprland's, it may match more than asked for: no filter here.
        hl.get_windows = function()
            if opts.get_windows_fails then
                error("no windows today")
            end
            return env.windows
        end
    end
    if opts.key_event ~= false then
        hl.is_key_down = function(code)
            return env.down[code] == true
        end
    end
    env.hl = hl

    local function find(keys, release)
        local out = {}
        for _, b in ipairs(env.binds) do
            if b.keys == keys and (b.o.release or false) == release then
                out[#out + 1] = b
            end
        end
        return out
    end

    function env.advance(ms)
        local target = env.now + ms
        while true do
            local best
            for _, t in ipairs(env.timers) do
                if t.enabled and t.at <= target and (not best or t.at < best.at) then
                    best = t
                end
            end
            if not best then
                break
            end
            env.now = best.at
            best.enabled = false
            best.fn()
        end
        env.now = target
    end

    local function modifier_down(code)
        for c in pairs(env.down) do
            if c ~= code and (c == ALT or c == alt_code or c == SHIFT) then
                return true
            end
        end
        return false
    end

    function env.press(code)
        env.down[code] = true
        local h = env.handlers["input.keyboard.key"]
        if h then
            h(code, env.now, 1)
        end
        if code == alt_code and not modifier_down(code) then
            for _, b in ipairs(find("Alt_L", false)) do
                b.fn()
            end
        end
    end

    function env.release(code)
        env.down[code] = nil
        local h = env.handlers["input.keyboard.key"]
        if h then
            h(code, env.now, 0)
        end
        if code == alt_code and not opts.drop_alt_release_bind then
            for _, b in ipairs(find("Alt_L", true)) do
                b.fn()
            end
        end
    end

    function env.button_press(name)
        for _, b in ipairs(find(name, false)) do
            b.fn()
        end
    end
    function env.button_release(name)
        for _, b in ipairs(find(name, true)) do
            b.fn()
        end
    end
    function env.scroll(name)
        if env.down[alt_code] then
            for _, b in ipairs(find("ALT + " .. name, false)) do
                b.fn()
            end
        end
    end

    function env.count(suffix)
        local n = 0
        for _, c in ipairs(env.execs) do
            if c:sub(-#suffix) == suffix then
                n = n + 1
            end
        end
        return n
    end

    function env.tap(code)
        env.press(code or alt_code)
        env.advance(50)
        env.release(code or alt_code)
    end
    function env.hold(ms)
        env.press(alt_code)
        env.advance(ms)
        env.release(alt_code)
    end

    local chunk = assert(load(SNIPPET, "snippet", "t", setmetatable({ hl = hl }, { __index = _G })))
    chunk()
    return env
end

local function new_default(opts)
    opts = opts or {}
    opts.drop_alt_release_bind = true -- mirror the real shadowing by default
    return new_env(opts)
end

local cases = {}
local function case(name, fn)
    cases[#cases + 1] = { name = name, fn = fn }
end
local function eq(got, want, what)
    if got ~= want then
        error(string.format("%s: expected %s, got %s", what, tostring(want), tostring(got)), 0)
    end
end

case("hold fires --trigger at 450 ms, not at 449", function()
    local e = new_default()
    e.press(ALT)
    e.advance(449)
    eq(#e.execs, 0, "execs at 449")
    e.advance(1)
    eq(e.count("--trigger"), 1, "trigger at 450")
    eq(#e.execs, 1, "total execs")
end)

case("release after a hold fires nothing; the next single tap fires nothing", function()
    local e = new_default()
    e.hold(1000)
    e.advance(100)
    e.tap()
    e.advance(1000)
    eq(e.count("--trigger"), 1, "trigger")
    eq(e.count("--links"), 0, "links")
end)

case("double tap fires --links once", function()
    local e = new_default()
    e.tap()
    e.advance(100)
    e.tap()
    e.advance(1000)
    eq(e.count("--links"), 1, "links")
    eq(#e.execs, 1, "total execs")
end)

case("two taps more than 450 ms apart fire nothing", function()
    local e = new_default()
    e.tap()
    e.advance(600)
    e.tap()
    e.advance(1000)
    eq(#e.execs, 0, "execs")
end)

case("three quick taps fire --links exactly once", function()
    local e = new_default()
    e.tap()
    e.advance(100)
    e.tap()
    e.advance(100)
    e.tap()
    e.advance(1000)
    eq(e.count("--links"), 1, "links")
    eq(#e.execs, 1, "total execs")
end)

case("Alt+Tab held 1 s fires nothing; the next hold works (regression)", function()
    local e = new_default()
    e.press(ALT)
    e.advance(100)
    e.press(TAB)
    e.advance(50)
    e.release(TAB)
    e.advance(1000)
    e.release(ALT)
    e.advance(1000)
    eq(#e.execs, 0, "execs after Alt+Tab")
    e.advance(1000)
    e.hold(600)
    eq(e.count("--trigger"), 1, "trigger after regression")
end)

case("another key between two taps fires nothing", function()
    local e = new_default()
    e.tap()
    e.advance(100)
    e.tap(KEY_A)
    e.advance(100)
    e.tap()
    e.advance(1000)
    eq(#e.execs, 0, "execs")
end)

case("tap then hold fires only --trigger", function()
    local e = new_default()
    e.tap()
    e.advance(100)
    e.hold(600)
    e.advance(1000)
    eq(e.count("--trigger"), 1, "trigger")
    eq(e.count("--links"), 0, "links")
end)

case("mouse button during a hold fires nothing; next hold works after release", function()
    local e = new_default()
    e.press(ALT)
    e.advance(100)
    e.button_press("mouse:272")
    e.advance(1000)
    e.release(ALT)
    eq(#e.execs, 0, "execs while dragging")
    e.button_release("mouse:272")
    e.advance(1000)
    e.hold(600)
    eq(e.count("--trigger"), 1, "trigger afterwards")
end)

case("button held before Alt fires nothing", function()
    local e = new_default()
    e.button_press("mouse:273")
    e.press(ALT)
    e.advance(1000)
    e.release(ALT)
    e.advance(1000)
    eq(#e.execs, 0, "execs")
end)

case("ALT+scroll during a hold fires nothing", function()
    local e = new_default()
    e.press(ALT)
    e.advance(100)
    e.scroll("mouse_up")
    e.advance(1000)
    e.release(ALT)
    eq(#e.execs, 0, "execs")
end)

case("hyprland_converter_cancel_alt cancels; the next hold works", function()
    local e = new_default()
    e.press(ALT)
    e.advance(100)
    -- the global lives in the snippet's environment, which falls back to _G
    _G.hyprland_converter_cancel_alt()
    e.advance(1000)
    e.release(ALT)
    eq(#e.execs, 0, "execs")
    e.advance(1000)
    e.hold(600)
    eq(e.count("--trigger"), 1, "trigger afterwards")
end)

case("Alt on keycode 133 works for hold and double tap", function()
    local e = new_default({ alt_code = 133 })
    e.hold(600)
    eq(e.count("--trigger"), 1, "trigger")
    e.advance(1000)
    e.tap()
    e.advance(100)
    e.tap()
    eq(e.count("--links"), 1, "links")
end)

case("duplicated press/release events still give one hold", function()
    local e = new_default()
    e.press(ALT)
    e.press(ALT)
    e.advance(600)
    e.release(ALT)
    e.release(ALT)
    e.advance(1000)
    eq(e.count("--trigger"), 1, "trigger")
    eq(#e.execs, 1, "total execs")
end)

case("a single duplicated tap gives nothing", function()
    local e = new_default()
    e.press(ALT)
    e.press(ALT)
    e.advance(50)
    e.release(ALT)
    e.release(ALT)
    e.advance(1000)
    eq(#e.execs, 0, "execs")
end)

case("0.55 fallback: hold and double tap work, no key event is registered", function()
    local e = new_env({ key_event = false })
    for _, n in ipairs(e.on_names) do
        if n == "input.keyboard.key" then
            error("hl.on called with input.keyboard.key", 0)
        end
    end
    e.hold(600)
    eq(e.count("--trigger"), 1, "trigger")
    e.advance(1000)
    e.tap()
    e.advance(100)
    e.tap()
    eq(e.count("--links"), 1, "links")
end)

local WHEEL = "hyprland-converter-wheel"

local function kills(e)
    local out = {}
    for _, c in ipairs(e.execs) do
        if c:find("^kill ") then
            out[#out + 1] = c
        end
    end
    return out
end

case("a click with wheels open sends SIGURG to each wheel, and only to wheels", function()
    local e = new_default({
        windows = {
            { class = WHEEL, pid = 111 },
            { class = "kitty", pid = 333 },
            { class = WHEEL, pid = 222 },
            { class = WHEEL, pid = 0 },
            { class = WHEEL },
        },
    })
    e.button_press("mouse:272")
    local sent = kills(e)
    eq(#sent, 2, "kills for one click")
    eq(sent[1], "kill -URG 111", "first")
    eq(sent[2], "kill -URG 222", "second")
    e.button_release("mouse:272")
    eq(#kills(e), 2, "a release sends nothing")
    for _, button in ipairs({ "mouse:273", "mouse:274" }) do
        e.button_press(button)
        e.button_release(button)
    end
    eq(#kills(e), 6, "every button counts")
end)

case("a click with no wheel open starts nothing", function()
    local e = new_default({ windows = { { class = "kitty", pid = 333 } } })
    e.button_press("mouse:272")
    e.button_press("mouse:273")
    eq(#e.execs, 0, "execs")
    local none = new_default()
    none.button_press("mouse:272")
    eq(#none.execs, 0, "execs without windows")
end)

case("a click survives a Hyprland without hl.get_windows or with a failing one", function()
    local e = new_default({ get_windows = false })
    e.button_press("mouse:272")
    eq(#e.execs, 0, "execs")
    local failing = new_default({ windows = { { class = WHEEL, pid = 1 } }, get_windows_fails = true })
    failing.button_press("mouse:272")
    eq(#failing.execs, 0, "execs")
    -- and the gesture is still cancelled by the click
    failing.press(ALT)
    failing.advance(100)
    failing.button_press("mouse:273")
    failing.advance(1000)
    failing.release(ALT)
    eq(#failing.execs, 0, "no gesture")
end)

local failed = 0
for _, c in ipairs(cases) do
    -- cancel_alt is a global of the most recent snippet; each case reloads it
    local ok, err = pcall(c.fn)
    if ok then
        print("ok   " .. c.name)
    else
        failed = failed + 1
        print("FAIL " .. c.name .. ": " .. tostring(err))
    end
end
print(string.format("%d/%d passed", #cases - failed, #cases))
os.exit(failed == 0 and 0 or 1)
