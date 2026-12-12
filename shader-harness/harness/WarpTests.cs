// SPDX-License-Identifier: MIT
// Synthetic, game-independent programs exercise the real Ampere -> SPIR-V path.
using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using Nx.Shaders.Ampere;
using Ryujinx.Graphics.Shader;
using Ryujinx.Graphics.Shader.Translation;
using O = Nx.Shaders.Ampere.Operand;

namespace SpirvHarness
{
    static class WarpTests
    {
        static O R(int n) => new(OperandKind.Reg, Reg:n);
        static O P(int n) => new(OperandKind.Pred, Reg:n);
        static O U(int n) => new(OperandKind.UReg, Reg:n);
        static O I(uint n) => new(OperandKind.Imm, ImmBits:n);
        static O SR(string n) => new(OperandKind.Special, Text:n);
        static O M(int reg) => new(OperandKind.Mem, Reg:reg);

        public static int Run(string output)
        {
            Directory.CreateDirectory(output);
            int count=0, refusals=0;
            // compute: a compute block (no SPH, work group from the control section). constData: c[0x1] table for BRX/BRXU,
            // placed right after the code area and pointed at by the accessor's constant offset/size. expectRefusal: the
            // block must NOT translate; the front end has to refuse it with this reason (a refusal is a pass here).
            void Test(string name, Action<Action<string,string,O[]>> emit, ShaderStage stage = ShaderStage.Fragment,
                      byte[] constData = null, string expectRefusal = null)
            {
                var instructions=new List<SassInst>();
                void Add(string op,string mods,params O[] operands) => instructions.Add(new(
                    instructions.Count*16,0,0,7,false,false,op,mods.Split('.',StringSplitOptions.RemoveEmptyEntries),operands,1,0));
                for(int r=0;r<4;r++) Add("MOV","",R(r),I(0));
                Add("S2R","",R(4),SR("SR_LANEID"));
                Add("ISETP","LT.U32.AND",P(0),P(7),R(4),I(16),P(7));
                emit((op,mods,args)=>Add(op,mods,args));
                Add("EXIT","");
                byte[] header=new byte[0x100 + (constData?.Length ?? 0)];
                constData?.CopyTo(header,0x100);
                BitConverter.GetBytes(5u<<10).CopyTo(header,0);
                BitConverter.GetBytes(15u).CopyTo(header,18*4);
                int constOff = constData == null ? 0 : 0x100, constSize = constData?.Length ?? 0;
                var gpu=new StaticGpuAccessor(header,constOff,constSize,stage,null);
                if(stage==ShaderStage.Compute) gpu.SetCompute(64,1,1,0x8000);
                var options=new TranslationOptions(TargetLanguage.Spirv,TargetApi.Vulkan,
                    stage==ShaderStage.Compute?TranslationFlags.Compute:TranslationFlags.None);
                var ctx=AmpereTranslator.CreateContext(gpu,options,instructions,out var program,
                    stageOverride: stage==ShaderStage.Compute?null:stage);
                ShaderProgram sp=null; string failure=null;
                try { sp=ctx.Translate(); } catch(Exception e) { failure=e.Message; }
                string reasons=string.Join(";",program.Unsupported);
                if (expectRefusal != null)
                {
                    if (!reasons.Contains(expectRefusal))
                        throw new Exception($"{name}: expected the block to be refused with '{expectRefusal}', got [{reasons}] error={failure}");
                    refusals++;
                    Console.WriteLine($"refused: {name} -> [{reasons}]");
                    return;
                }
                if(failure!=null) throw new Exception(name+": "+failure);
                if(program.Unsupported.Count!=0 || sp?.BinaryCode==null) throw new Exception(name+": "+reasons);
                File.WriteAllBytes(Path.Combine(output,name+".spv"),sp.BinaryCode);
                // Verify that the exercised operation survived optimisation into the module.
                var ops = new HashSet<uint>();
                uint[] words = new uint[sp.BinaryCode.Length/4];
                Buffer.BlockCopy(sp.BinaryCode,0,words,0,sp.BinaryCode.Length);
                for(int i=5;i<words.Length;i+=(int)(words[i]>>16)) {
                    if((words[i]>>16)==0) throw new Exception(name+": malformed SPIR-V");
                    ops.Add(words[i]&65535);
                }
                if ((name.StartsWith("shfl_") || name.StartsWith("redux_") || name.StartsWith("match")) && !ops.Contains(345))
                    throw new Exception(name+": missing subgroup shuffle");
                if ((name.StartsWith("vote_") || name.StartsWith("redux_") || name.StartsWith("match")) && !ops.Contains(339))
                    throw new Exception(name+": missing subgroup ballot");
                if (name.StartsWith("sured_"))
                {
                    // TextureFlags decides the atomic; the expected SPIR-V opcode differs for the signed and unsigned
                    // variants of MIN/MAX (the synthetic image's declared format is not atomic-typed, so the harness
                    // falls back to R32Sint).
                    uint[] want = name.Substring(6) switch
                    {
                        "add" => new uint[]{234},
                        "min" => new uint[]{236,237},
                        "max" => new uint[]{238,239},
                        "inc" => new uint[]{232},
                        "dec" => new uint[]{233},
                        "and" => new uint[]{240},
                        "or"  => new uint[]{241},
                        "xor" => new uint[]{242},
                        _ => throw new Exception(name+": unknown reduction op"),
                    };
                    if (!want.Any(ops.Contains))
                        throw new Exception(name+": missing the image atomic for its operation");
                }
                File.WriteAllBytes(Path.Combine(output,name+".spv"),sp.BinaryCode);
                count++;
            }
            foreach(string sr in new[]{"LANEID","EQMASK","LTMASK","LEMASK","GTMASK","GEMASK"})
                Test(sr,a=>a("S2R","",new[]{R(0),SR("SR_"+sr)}));
            foreach(string mode in new[]{"IDX","UP","DOWN","BFLY"})
                foreach(uint c in new uint[]{0,7,31,0x1800,0x1807,0x181f})
                    Test("shfl_"+mode+"_"+c,a=>{
                        a("SHFL",mode,new[]{P(1),R(0),R(4),I(39),I(c)});
                        a("SEL","",new[]{R(1),I(1),I(0),P(1)});
                    });
            foreach(string mode in new[]{"ANY","ALL","EQ"})
                Test("vote_"+mode,a=>{
                    a("VOTE",mode,new[]{R(0),P(1),P(0)});
                    a("SEL","",new[]{R(1),I(1),I(0),P(1)});
                });
            foreach(string mode in new[]{"SUM","AND","OR","XOR","MIN","MAX","MIN.S32","MAX.S32"})
                Test("redux_"+mode,a=>{a("REDUX",mode,new[]{U(0),R(4)});a("MOV","",new[]{R(0),U(0)});});
            Test("match",a=>{a("MATCH","ALL",new[]{P(1),R(0),R(4)});a("SEL","",new[]{R(1),I(1),I(0),P(1)});});
            Test("match64",a=>{a("MOV","",new[]{R(5),R(4)});a("MATCH","ALL.U64",new[]{P(1),R(0),R(4)});a("SEL","",new[]{R(1),I(1),I(0),P(1)});});
            Test("matchany",a=>a("MATCH","ANY",new[]{R(0),R(4)}));
            Test("matchany64",a=>{a("MOV","",new[]{R(5),R(4)});a("MATCH","ANY.U64",new[]{R(0),R(4)});});
            // SURED.D (XB3 blocks 5f722ce1044057c7 / be38679c314933f6): an image reduction through a handle. The program
            // must still reach SPIR-V as a real image atomic even though nothing reads the result.
            foreach (string op in new[]{"ADD","MIN","MAX","INC","DEC","AND","OR","XOR"})
                Test("sured_"+op.ToLowerInvariant(),a=>{
                    a("SURED","D.2D."+op+".STRONG.GPU.IGN",new[]{M(0),R(2),I(0),I(0xc)});
                });
            // ---- compute stage (NVN2 control +0x56 = 5), the stage the rejected census candidates claimed ----
            // BRX/BRXU find their targets through a jump table in the constant data: the index is clamped ("IMNMX.U32 Ri, Ri,
            // n"), scaled to bytes ("SHF.L.U32 Rj, Ri, 2") and read ("LDC Rk, c[0x1][Rj+off]"), then "BRX Rk -base" selects
            // the entry. Four real compute blocks of the corpus use that form and all four translate; the rejected
            // candidates contain no table at all, which is the whole reason they reported "jump table not found". The two
            // "refuse_" programs pin that fail-closed behaviour: a block with no table or with a misaligned constant operand
            // must be refused, never shipped. BRXU (0x958) is the uniform-datapath variant; no real block in the corpus uses
            // it, so its program is coverage of the front end's UReg chain, not evidence of real use.
            byte[] table = new byte[12];
            BitConverter.GetBytes(0x30).CopyTo(table,0);
            BitConverter.GetBytes(0x40).CopyTo(table,4);
            BitConverter.GetBytes(0x50).CopyTo(table,8);
            Test("compute_brx_table",a=>{
                a("IMNMX","U32",new[]{R(1),R(0),I(2),P(7)});
                a("SHF","L.U32",new[]{R(2),R(1),I(2),R(255)});
                a("LDC","",new[]{R(3),new O(OperandKind.CBuf,Bank:1,IndexReg:2)});
                a("BRX","",new[]{new O(OperandKind.Other,Text:"R3 -0x30")});
                a("MOV","",new[]{R(4),I(1)});
                a("MOV","",new[]{R(4),I(2)});
                a("MOV","",new[]{R(4),I(4)});
            }, ShaderStage.Compute, table);
            Test("compute_brxu_table",a=>{
                a("UIMNMX","U32",new[]{U(1),U(0),I(2),P(7)});
                a("USHF","L.U32",new[]{U(2),U(1),I(2),U(63)});
                a("ULDC","",new[]{U(3),new O(OperandKind.CBuf,Bank:1,IndexReg:2,IndexIsUReg:true)});
                a("BRXU","",new[]{new O(OperandKind.Other,Text:"UR3 -0x30")});
                a("MOV","",new[]{R(4),I(1)});
                a("MOV","",new[]{R(4),I(2)});
                a("MOV","",new[]{R(4),I(4)});
            }, ShaderStage.Compute, table);
            Test("refuse_brx_no_table",a=>{
                a("BRX","",new[]{new O(OperandKind.Other,Text:"R3 -0x30")});
            }, ShaderStage.Compute, null, "jump table not found");
            // F2FP.PACK_AB.RP: two f32 sources into one packed f16 pair, the compute blocks' fp16 output path.
            Test("compute_f2fp_pack_ab_rp",a=>{
                a("F2FP","PACK_AB.RP",new[]{R(0),R(1),R(2),P(7)});
            }, ShaderStage.Compute);
            // F2I.FTZ.S16.CEIL out of an aligned constant word: the instruction form translates; the rejected block reported
            // "unaligned constant buffer offset", i.e. its operand came from data that is not SASS.
            Test("compute_f2i_s16_ceil",a=>{
                a("F2I","FTZ.S16.CEIL",new[]{R(0),new O(OperandKind.CBuf,Bank:0,Offset:0x10)});
            }, ShaderStage.Compute);
            Test("refuse_f2i_unaligned_cbuf",a=>{
                a("F2I","FTZ.S16.CEIL",new[]{R(0),new O(OperandKind.CBuf,Bank:0,Offset:0x12)});
            }, ShaderStage.Compute, null, "unaligned constant buffer offset");
            Console.WriteLine($"PASS: {count} synthetic Ampere warp programs translated to {output}");
            if (refusals != 0) Console.WriteLine($"PASS: {refusals} synthetic Ampere blocks refused with the expected reason (fail-closed)");
            return 0;
        }
    }
}
