Texture2D<float4> desktop : register(t0);

cbuffer Sdr : register(b0) {
    float white;
    float3 unused;
};

float4 vs_main(uint id : SV_VertexID) : SV_POSITION {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
}

float4 ps_sdr(float4 pos : SV_POSITION) : SV_TARGET {
    float3 c = saturate(desktop.Load(int3(pos.xy, 0)).rgb / white);
    float3 low = c * 12.92;
    float3 high = 1.055 * pow(max(c, 0.0031308), 1.0 / 2.4) - 0.055;
    return float4(c <= 0.0031308 ? low : high, 1.0);
}
