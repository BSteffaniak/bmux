-- Performance owns resource-to-color policy; rendering stays nonanimated.
local colors = bmux.module("performance-colors-v1")
local latest = { panes = {}, system = {} }
-- The retained `bmux.performance/theme-header-state` value; empty until the
-- performance plugin publishes it, which shows the default header.
local header_state = {}

local function format_memory(bytes)
    local mib = bytes / 1048576
    if mib >= 1023.5 then
        return string.format("%.1fG", mib / 1024)
    end
    return string.format("%dM", math.floor(mib + 0.5))
end

-- The header settings the performance plugin publishes (chosen in the
-- performance theme's settings form): whether the header shows, which
-- figures it shows in which order, and whether CPU is a share of the whole
-- machine or the raw sum over cores.
local function header_settings()
    local settings = header_state
    local metrics = {}
    for _, metric in ipairs(settings.metrics or {}) do
        table.insert(metrics, metric)
    end
    if #metrics == 0 then
        metrics = { "cpu", "memory", "process_count" }
    end
    return {
        enabled = settings.enabled ~= false,
        metrics = metrics,
        raw_cpu = settings.cpu_percent_mode == "raw_core_sum",
    }
end

local function header_part(header, metric, metrics)
    if metric == "cpu" then
        if not metrics.available then
            return "CPU --"
        end
        local cpu
        if header.raw_cpu then
            cpu = math.max(0, metrics.cpu_percent or 0)
        else
            cpu = math.max(0, math.min(100, metrics.cpu_normalized_percent or 0))
        end
        return string.format("CPU %d%%", math.floor(cpu + 0.5))
    elseif metric == "memory" then
        if not metrics.available then
            return "MEM --"
        end
        return "MEM " .. format_memory(metrics.memory_bytes or 0)
    elseif metric == "process_count" then
        if not metrics.available then
            return "P --"
        end
        return string.format("P %d", metrics.process_count or 0)
    end
    return nil
end

local function header_parts(header, metrics)
    local parts = {}
    for _, metric in ipairs(header.metrics) do
        local part = header_part(header, metric, metrics)
        if part ~= nil then
            table.insert(parts, part)
        end
    end
    return parts
end

local function render(message)
    local surfaces = {}
    local component = message.component or {}
    local settings = component.settings or {}
    local entrypoint = component.entrypoint or "all"
    local header = header_settings()
    for _, pane in ipairs(message.panes or {}) do
        -- Every figure is the pane's process tree: CPU (the heat color is
        -- always computed from its share of the whole machine), resident
        -- memory, and the number of processes.
        local metrics = colors.metrics(latest, pane)
        local heat = colors.heat(latest, pane, settings)
        local r, g, b = colors.color(heat)
        local fg = bmux.rgb(math.floor(r), math.floor(g), math.floor(b))
        local parts = header_parts(header, metrics)
        local glyphs, z = "single-line", 11
        if pane.focused or heat >= 80 then
            glyphs, z = "thick", 14
        elseif heat >= 50 then
            glyphs, z = "rounded", 12
        end
        local cmds = {}
        if entrypoint == "all" or entrypoint == "border" then
            table.insert(cmds, {
                kind = "semantic_border", rect = pane.rect, z = z,
                fallback_glyphs = glyphs,
                thickness_px = pane.focused and 3 or 1,
                radius_px = pane.focused and 2 or 0,
                style = { fg = fg, bold = pane.focused or heat >= 50 },
            })
        end
        if header.enabled and (entrypoint == "all" or entrypoint == "header") then
            table.insert(cmds, {
                kind = "text", col = pane.rect.x + 2, row = pane.rect.y, z = z + 1,
                text = " " .. table.concat(parts, " ") .. " ",
                style = { fg = fg, bold = true },
            })
        end
        surfaces[pane.id] = cmds
    end
    return { surfaces = surfaces }
end

function decorate(message)
    if message.kind == "event" and message.event ~= nil then
        if message.event.source == "bmux.performance/metrics-state" then
            latest = message.event.payload or message.event.snapshot or latest
        elseif message.event.source == "bmux.performance/theme-header-state" then
            header_state = message.event.payload or header_state
        end
    elseif message.kind == "render" then
        return render(message)
    end
    return nil
end
