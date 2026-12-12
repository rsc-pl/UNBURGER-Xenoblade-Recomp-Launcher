// What Ryujinx's shader translator asks of "the GPU", answered from the shader file alone.
//
// In the emulator these queries read live Maxwell state (bound constant buffers, the texture pool, the 3D engine
// registers). Offline we only have the code block and its NVN control section, so every answer is either read from
// those or a fixed default. The defaults that stand in for draw-time state are the ones our runtime will have to key
// a variant cache on.

using Ryujinx.Graphics.Shader;
using Ryujinx.Graphics.Shader.CodeGen;
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;

namespace SpirvHarness
{
    sealed class StaticGpuAccessor : IGpuAccessor
    {
        // Vulkan descriptor layout, identical to Ryujinx's Vulkan backend (PipelineBase / Constants.cs there):
        // one set per resource kind, and a fixed binding range per stage inside each set.
        public const int UniformSet = 0, StorageSet = 1, TextureSet = 2, ImageSet = 3;
        public const int MaxUniformBuffersPerStage = 18;   // c[0]..c[17]
        public const int MaxStorageBuffersPerStage = 16;
        public const int MaxTexturesPerStage = 64;
        public const int MaxImagesPerStage = 16;
        const int ShaderStages = 5;                         // vertex, tess ctrl, tess eval, geometry, fragment
        const int ReservedUniformBuffers = 1;               // binding 0 of each stage range: the translator's support buffer

        readonly byte[] _code;        // the whole code block (0x30-byte NVN header, SPH, instructions, constant data)
        readonly int _constOff, _constSize;
        readonly int _stageSlot;      // 0 vertex/compute, 1 fragment (Ryujinx's GetStageIndex remap)
        int _localX, _localY, _localZ, _sharedSize;
        int _staticTextures, _staticImages, _arrayTextures, _arrayImages;
        // Tessellation evaluation input layout (domain, spacing, winding) from the NVN2 control section; see TessFromNvn2Control.
        readonly TessPatchType _tessPatchType = TessPatchType.Triangles;
        readonly TessSpacing _tessSpacing = TessSpacing.EqualSpacing;
        readonly bool _tessCw;

        public readonly List<string> Messages = new();
        // Draw-time queries the translator made for this shader (what a runtime variant would have to key on).
        public readonly SortedSet<string> DrawTimeQueries = new();

        public StaticGpuAccessor(byte[] code, int constOff, int constSize, ShaderStage stage, byte[] ctrl)
        {
            // Pad so that the decoder may read past the program end (it asks for minimum sizes) without bounds errors.
            _code = new byte[(code.Length + 0x1000 + 7) & ~7];
            code.CopyTo(_code, 0);
            _constOff = constOff;
            _constSize = constSize;
            // Ryujinx's Vulkan stage slots: vertex/compute 0, fragment 1, geometry 2, tessellation control 3, evaluation 4.
            _stageSlot = stage switch
            {
                ShaderStage.Fragment => 1,
                ShaderStage.Geometry => 2,
                ShaderStage.TessellationControl => 3,
                ShaderStage.TessellationEvaluation => 4,
                _ => 0,
            };
            // Compute work-group size: control section +0x748..+0x750 (verified against BNSH reflection, SHADERS.md).
            _localX = _localY = _localZ = 1;
            if (Program.IsNvn2(ctrl))
            {
            // NVN2 (Switch 2) control section: work group +0x58..+0x60, shared memory +0x50.
                if (stage == ShaderStage.Compute)
                {
                    _localX = Math.Max(1, BitConverter.ToInt32(ctrl, 0x58));
                    _localY = Math.Max(1, BitConverter.ToInt32(ctrl, 0x5c));
                    _localZ = Math.Max(1, BitConverter.ToInt32(ctrl, 0x60));
                    // +0x50 is the documented field but the 3.0.1 build leaves it 0 on every compute block and puts the
                    // size at +0x64 (4,864 to 10,496 bytes there, 0 on every graphics block). Declaring 0 made the
                    // translator use its 4 KB default, so the emulated LDSM/LDS/STS read past the block and the upscaler's
                    // output came out as regular vertical stripes.
                    // EXPERIMENT: declare 32 KB for every NVN2 compute block. +0x50 is 0 on the 3.0.1 compute
                    // blocks and +0x64 (4,864..10,496) may not be the size at all; an under-declared block makes the emulated
                    // LDSM/LDS/STS read past it and the NDSR network saturate to white.
                    _sharedSize = Math.Max(0x8000, Math.Max(BitConverter.ToInt32(ctrl, 0x50), BitConverter.ToInt32(ctrl, 0x64)));
                }
                if (stage == ShaderStage.TessellationEvaluation)
                    (_tessPatchType, _tessSpacing, _tessCw) = TessFromNvn2Control(ctrl, Messages);
            }
            else if (ctrl != null && ctrl.Length >= 0x754)
            {
                _localX = Math.Max(1, BitConverter.ToInt32(ctrl, 0x748));
                _localY = Math.Max(1, BitConverter.ToInt32(ctrl, 0x74c));
                _localZ = Math.Max(1, BitConverter.ToInt32(ctrl, 0x750));
            }
            // Shared memory bytes: control +0x754 (0 exactly for the compute shaders without shared memory). Without
            // it the translator declares its default, 0xc000, past the 32 KB Metal allows.
            if (!Program.IsNvn2(ctrl) && ctrl != null && ctrl.Length >= 0x758) _sharedSize = BitConverter.ToInt32(ctrl, 0x754);
        }

        /// CUDA kernels: the work group and static shared memory come from the kernel descriptor, not a control section.
        public void SetCompute(int x, int y, int z, int sharedBytes)
        {
            (_localX, _localY, _localZ, _sharedSize) = (Math.Max(1, x), Math.Max(1, y), Math.Max(1, z), sharedBytes);
        }

        // NVN2 tessellation evaluation blocks keep their GLSL input layout in the control section as GL enums: +0x58 domain
        // (GL_TRIANGLES 4, GL_QUADS 7, GL_ISOLINES 0x8e7a), +0x5c spacing (GL_EQUAL 0x202, GL_FRACTIONAL_ODD 0x8e7b,
        // GL_FRACTIONAL_EVEN 0x8e7c), +0x64 winding (GL_CW 0x900, GL_CCW 0x901). All 527 tes blocks of the corpus have
        // 4 / 0x8e7b / 0x901 = layout(triangles, fractional_odd_spacing, ccw); their SASS confirms the triangle domain (reads
        // gl_TessCoord.xy, computes z = 1 - x - y). (Geometry blocks keep their input primitive at +0x58 the same way.)
        // Ryujinx gets the same three values from the Maxwell register SetTessellationParameters, which the driver fills from
        // these. The winding goes in as GL states it: Ryujinx's SPIR-V back end inverts it for Vulkan's upper-left domain origin.
        static (TessPatchType, TessSpacing, bool) TessFromNvn2Control(byte[] ctrl, List<string> messages)
        {
            uint prim = BitConverter.ToUInt32(ctrl, 0x58), spacing = BitConverter.ToUInt32(ctrl, 0x5c), order = BitConverter.ToUInt32(ctrl, 0x64);
            TessPatchType pt = prim switch
            {
                0x0007 => TessPatchType.Quads,
                0x8e7a => TessPatchType.Isolines,
                _ => TessPatchType.Triangles,
            };
            TessSpacing sp = spacing switch
            {
                0x8e7b => TessSpacing.FractionalOddSpacing,
                0x8e7c => TessSpacing.FractionalEventSpacing,
                _ => TessSpacing.EqualSpacing,
            };
            if (prim is not (0x4 or 0x7 or 0x8e7a) || spacing is not (0x202 or 0x8e7b or 0x8e7c) || order is not (0x900 or 0x901))
                lock (messages) messages.Add($"tessellation layout not recognised: control +0x58 0x{prim:x} +0x5c 0x{spacing:x} +0x64 0x{order:x}");
            return (pt, sp, order == 0x900);
        }

        public void Log(string message)
        {
            lock (Messages) Messages.Add(message);
        }

        // "GPU addresses" are offsets in the code block: the harness passes the program start (0x30 or 0x100).
        public ReadOnlySpan<ulong> GetCode(ulong address, int minimumSize)
        {
            return MemoryMarshal.Cast<byte, ulong>(new ReadOnlySpan<byte>(_code, (int)address, _code.Length - (int)address));
        }

        // Hypothesis tested by this harness: the constant data the compiler appended to the block (control +0x700)
        // is what NVN binds as c[1]. The translator reads c[1] to follow indirect branch (BRX) jump tables.
        public uint ConstantBuffer1Read(int offset)
        {
            return offset >= 0 && offset + 4 <= _constSize ? BitConverter.ToUInt32(_code, _constOff + offset) : 0;
        }

        // NVN2 constant banks 18..31 (c[0x18]: push constants) and storage slots 16..31 get a range after every stage's Maxwell-sized
        // range, so the bindings of Ryujinx's layout keep their numbers (ampere-resource-slots.patch).
        const int ExtraUniformBuffersPerStage = 14, ExtraStorageBuffersPerStage = 16;

        public SetBindingPair CreateConstantBufferBinding(int index)
        {
            if (index >= MaxUniformBuffersPerStage)
                return new(UniformSet, ShaderStages * MaxUniformBuffersPerStage + ReservedUniformBuffers + _stageSlot * ExtraUniformBuffersPerStage + index - MaxUniformBuffersPerStage);
            return new(UniformSet, _stageSlot * MaxUniformBuffersPerStage + index + ReservedUniformBuffers);
        }

        public SetBindingPair CreateStorageBufferBinding(int index)
        {
            if (index >= MaxStorageBuffersPerStage)
                return new(StorageSet, ShaderStages * MaxStorageBuffersPerStage + _stageSlot * ExtraStorageBuffersPerStage + index - MaxStorageBuffersPerStage);
            return new(StorageSet, _stageSlot * MaxStorageBuffersPerStage + index);
        }

        // Single textures: per stage, 2 x max slots (plain textures first, buffer textures in the upper half).
        // Arrays (bindless turned into an array of textures): after every stage's range, counted from there.
        public SetBindingPair CreateTextureBinding(int count, bool isBuffer)
        {
            int binding = count == 1
                ? _stageSlot * MaxTexturesPerStage * 2 + (_staticTextures++) + (isBuffer ? MaxTexturesPerStage : 0)
                : MaxTexturesPerStage * ShaderStages * 2 + _arrayTextures++;
            return new(TextureSet, binding);
        }

        public SetBindingPair CreateImageBinding(int count, bool isBuffer)
        {
            int binding = count == 1
                ? _stageSlot * MaxImagesPerStage * 2 + (_staticImages++) + (isBuffer ? MaxImagesPerStage : 0)
                : MaxImagesPerStage * ShaderStages * 2 + _arrayImages++;
            return new(ImageSet, binding);
        }

        // Per-texture state that lives in the texture/sampler descriptors at draw time. Defaults: 2D, normalized
        // coordinates, RGBA8 (the last one only matters for typed image access).
        public SamplerType QuerySamplerType(int handle, int cbufSlot = -1)
        {
            DrawTimeQueries.Add("samplerType");
            return BufferTextures.Contains((cbufSlot, handle)) ? SamplerType.TextureBuffer : SamplerType.Texture2D;
        }

        // Texture handles (constant bank slot as the translator passes it, handle word) that the GLSLC reflection declares as buffer
        // samplers (samplerBuffer / isamplerBuffer / usamplerBuffer): their 1D fetches become texelFetch on a texel buffer.
        public readonly HashSet<(int Slot, int Handle)> BufferTextures = new();

        public bool QueryTextureCoordNormalized(int handle, int cbufSlot = -1)
        {
            DrawTimeQueries.Add("coordNormalized");
            return true;
        }

        public TextureFormat QueryTextureFormat(int handle, int cbufSlot = -1)
        {
            DrawTimeQueries.Add("textureFormat");
            return TextureFormat.R8G8B8A8Unorm;
        }

        public bool QueryHasUnalignedStorageBuffer()
        {
            DrawTimeQueries.Add("unalignedStorage");
            return false;
        }

        // NVN2: the runtime never writes the driver's c[0] draw parameters (0x640 base vertex, 0x644 base instance, 0x648 draw
        // index) but passes them to Vulkan, so Ryujinx's DrawParametersReplace reads them from the built-ins instead.
        public bool DrawParametersFromBuiltIns;

        public bool QueryHasConstantBufferDrawParameters()
        {
            DrawTimeQueries.Add("drawParameters");
            return DrawParametersFromBuiltIns;
        }

        public int QueryComputeLocalSizeX() => _localX;
        public int QueryComputeLocalSizeY() => _localY;
        public int QueryComputeLocalSizeZ() => _localZ;
        public int QueryComputeSharedMemorySize() => _sharedSize;  // 0: the translator uses 4 KB (never happens here)

        // Sizes of bindless arrays: pool sizes are draw-time state; a fixed bound makes the SPIR-V valid. Handles index the pools
        // with 20 texture bits and 12 sampler bits, so 4096 covers every sampler id; textures default to 65536 (Eden-NS2 saw ids
        // past 6000 in Fortune's Weave). --texture-pool / --sampler-pool override them; the runtime's pool arrays must match.
        public static int TexturePoolLength = 65536, SamplerPoolLength = 4096;
        public int QuerySamplerArrayLengthFromPool() { DrawTimeQueries.Add("poolSize"); return SamplerPoolLength; }
        public int QueryTextureArrayLengthFromPool() { DrawTimeQueries.Add("poolSize"); return TexturePoolLength; }
        public int QueryTextureArrayLengthFromBuffer(int slot) { DrawTimeQueries.Add("cbufSize"); return 32; }

        // Default graphics state: triangles, no alpha test (emulated in the shader on Vulkan), every vertex attribute
        // and render target float, origin upper left (what Ryujinx passes on Vulkan). All of it is draw-time state.
        public GpuGraphicsState QueryGraphicsState()
        {
            return new GpuGraphicsState(
                earlyZForce: false,
                topology: InputTopology.Triangles,
                tessCw: _tessCw,
                tessPatchType: _tessPatchType,
                tessSpacing: _tessSpacing,
                alphaToCoverageEnable: false,
                alphaToCoverageDitherEnable: false,
                viewportTransformDisable: false,
                depthMode: false,
                programPointSizeEnable: false,
                pointSize: 1f,
                alphaTestCompare: AlphaTestOp.Always,
                alphaTestReference: 0f,
                attributeTypes: default,
                hasConstantBufferDrawParameters: false,
                fragmentOutputTypes: default,
                dualSourceBlendEnable: false,
                yNegateEnabled: false,
                originUpperLeft: true,
                halvePrimitiveId: false);
        }

        // Host = MoltenVK on the Apple M1, with the choices Ryujinx's Vulkan backend makes.
        // DesktopHost (default, --host desktop): a desktop Vulkan 1.3 GPU with the choices Ryujinx's Vulkan backend
        // makes there (full precision, geometry shaders, float64). --host moltenvk reproduces Wonder's original answers.
        public static bool DesktopHost = true;
        public bool QueryHostReducedPrecision() => !DesktopHost;         // Ryujinx does this on MoltenVK
        public bool QueryHostSupportsGeometryShader() => DesktopHost;
        public bool QueryHostSupportsGeometryShaderPassthrough() => false;
        public bool QueryHostSupportsTransformFeedback() => false;
        public bool QueryHostSupportsShaderFloat64() => DesktopHost;
        public bool QueryHostSupportsShaderBallot() => false;
        public bool QueryHostSupportsViewportMask() => false;
        public bool QueryHostSupportsNonConstantTextureOffset() => false;
        public bool QueryHostSupportsTextureShadowLod() => false;
        public bool QueryHostSupportsFragmentShaderInterlock() => false;   // No SPV_EXT_fragment_shader_interlock dependency (only the rare ordered-fragment shaders lose their ordering)
        public bool QueryHostSupportsShaderNonUniformIndexing() => true;
        // Maxwell's TLD4 rounds a coordinate that sits between two texels one way; AMD and Intel round it the other, which
        // is what draws a rim of fog or shadow around every object edge on those hosts (xc2-recomp 0.1.13 docs/maxwell.md
        // 2.10: BotW "shadow artifacts at object edges (AMD)", TotK "dark lines along wall and floor edges"). Ryujinx's
        // TexturePass biases the gather coordinate by 1/(size * 2^(bits+1)) when this is non-zero. XC2's cloud-sea depth
        // pass (7dc3d6e8: two TLD4 gathers at x-0.25 and x+1.75, i.e. exactly on texel boundaries) is the case in point.
        // NXRT_HARNESS_GATHER_BIAS=<bits> (RADV reports subTexelPrecisionBits 8); 0 keeps Maxwell's own rounding.
        public static readonly int GatherBiasPrecision =
            int.TryParse(Environment.GetEnvironmentVariable("NXRT_HARNESS_GATHER_BIAS"), out int gatherBits) ? gatherBits : 0;
        public int QueryHostGatherBiasPrecision() => GatherBiasPrecision;
        // Offline modules run on any Vulkan subgroup size. 128 selects Ryujinx's
        // portable warp paths (four ballot words), not a required hardware size.
        // Lane ID / base / ballot selection fold away on native 32-lane GPUs.
        public int QueryHostSubgroupSize() => 128;
    }
}
