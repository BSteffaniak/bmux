// Every part of the language that shaders written for Ghostty (glslang) lean on.
#extension GL_OES_standard_derivatives : enable
precision mediump float;
uniform sampler2D iChannel0;
uniform vec3 iResolution;

#define PI 3.14159265
#define saturate(x) clamp(x, 0.0, 1.0)
#define ROT(a) mat2(cos(a), -sin(a), sin(a), cos(a))
#ifdef GL_ES
#define SCALE 1.0
#else
#define SCALE 2.0
#endif
#if 1
#define LOOPS 4
#endif

const vec2 POINTS[3] = vec2[3](vec2(0.0), vec2(1.0, 0.0), vec2(0.0, 1.0));
const vec3 TINT = vec3(1.0, 0.7, 0.2);
float counter = 0.0;

struct Ray {
    vec3 origin;
    vec3 direction;
};

vec4 blur(sampler2D map, vec2 uv, float radius);
float noise(in vec2 p) { return fract(sin(dot(p, vec2(12.9898, 78.233))) * 43758.5453); }
float noise(vec3 p) { return noise(p.xy + p.z); }

void bump(inout float value, out vec2 parts) {
    value += 1.0;
    parts = vec2(value, -value);
}

Ray make(vec2 uv) {
    Ray ray;
    ray.origin = vec3(uv, 0);
    ray.direction = normalize(vec3(uv - 0.5, 1));
    return ray;
}

vec4 blur(sampler2D map, vec2 uv, float radius) {
    vec4 sum = vec4(0);
    for (int x = -1; x <= 1; x++) {
        for (int y = -1; y <= 1; ++y) {
            sum += texture(map, uv + vec2(x, y) * radius / iResolution.xy);
        }
    }
    return sum / 9.;
}

vec4 twice(sampler2D map, vec2 uv) { return 2.0 * blur(map, uv, 1.0); }

int pick(int index) {
    switch (index) {
        case 0:
            return 3;
        case 1:
        case 2: {
            index += 2;
            break;
        }
        case 5:
        case 6:
            if (index > 5) return 1;
            else return 2;
        default:
            index = index + 7;
    }
    return index;
}

void mainImage(out vec4 fragColor, in vec2 fragCoord) {
    vec2 uv = fragCoord / iResolution.xy, p = (2. * fragCoord - iResolution.xy) / iResolution.y;
    p *= ROT(iTime * .1);
    p.x *= iResolution.x / iResolution.y;
    vec2 parts;
    bump(counter, parts);
    Ray ray = make(uv);
    float a = atan(p.y, p.x), d = length(p), i = 0.0;
    vec3 color = vec3(0);
    for (float k = 0.; k < 4.; k += 1., i++) {
        if (k > 2.) continue;
        color += TINT * smoothstep(.1, .0, abs(d - k * .1)) * pow(saturate(d), 1.5);
        if (d > 9.) break;
    }
    int n = 0;
    while (n < LOOPS) { n++; }
    do { n--; } while (n > 0);
    for (int j = 0; j < 3; j++) color.rg += POINTS[j] * .01;
    color += texture2D(iChannel0, uv).rgb * SCALE;
    color += texelFetch(iChannel0, ivec2(fragCoord), 0).rgb;
    color += textureLod(iChannel0, uv, 0.0).rgb;
    color += twice(iChannel0, uv).rgb;
    color += float(textureSize(iChannel0, 0).x) * 1e-9;
    color.xy = color.yx;
    color = mix(color, color.bgr, d > .5 ? 1.0 : 0.0);
    color *= mat3(1.0) * vec3(noise(uv), noise(ray.direction), noise(uv.yx));
    bool on = !(d < .1) && (a > 0. || iFocus == 1) ^^ false;
    color += on ? vec3(.01) : vec3(0.);
    color += mod(iTime, 2.0) + fwidth(d) + dFdx(a) * 0. + float(pick(n) & 3) + float(uint(3) >> 1u);
    if (all(greaterThan(color, vec3(5.0))) || any(isnan(color)) || isinf(d)) { color = vec3(1); }
    color = clamp(color, 0., 1.);
    float weights[5] = float[](0.2, 0.2, 0.2, 0.2, 0.2);
    for (int j = 0; j < weights.length(); j++) color *= 1.0 + weights[j] * 0.0;
    vec4 cursor = iCurrentCursor, before = iPreviousCursor;
    float progress = clamp((iTime - iTimeCursorChange) / .3, 0., 1.);
    color = mix(color, iCurrentCursorColor.rgb, (1. - progress) * step(distance(cursor.xy, before.xy), 0.));
    color += iPalette[3] * iBackgroundColor * 0.;
    if (iCurrentCursorStyle == CURSORSTYLE_BAR) color.r = iChannelResolution[0].x * 0.0 + iMouse.x * 0.0;
    fragColor = vec4(color, 1);
}
