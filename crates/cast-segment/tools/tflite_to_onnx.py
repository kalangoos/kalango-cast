#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Convert Google's MediaPipe selfie segmenter (.tflite) into the ONNX graph cast-segment embeds.

Why a converter of our own: the TFLite file ends in MediaPipe's custom operator
`Convolution2DTransposeBias`, which tf2onnx and tflite2onnx do not know. The rest of the graph is a
small, fully static CNN (CONV_2D, DEPTHWISE_CONV_2D, HARD_SWISH, RELU, LOGISTIC, ADD, MUL, global
AVERAGE_POOL_2D / MEAN, RESIZE_BILINEAR and DEQUANTIZE of fp16 constants), so each operator is mapped
explicitly here and anything else stops the conversion.

What changes on the way:
- layout: TFLite is NHWC, the ONNX graph is NCHW. The graph input is planar RGB `input`
  [1, 3, H, W] in [0, 1]; the output `mask` is [1, 1, H, W], the person probability in [0, 1];
- weights: the fp16 constants are widened to fp32 (exactly what TFLite's DEQUANTIZE does at load time);
- padding: TFLite's SAME/VALID become explicit ONNX pads computed from the static shapes;
- RESIZE_BILINEAR (half-pixel centres) becomes two MatMuls with its interpolation matrices, the same
  arithmetic in a form tract runs fast;
- MediaPipe's Convolution2DTransposeBias becomes a standard ConvTranspose with bias.

Dev-time tool only (never shipped). Needs `tflite`, `onnx` and `numpy` (see docs/MODELO-SEGMENTACAO.md):

    python -I tflite_to_onnx.py selfie_segmenter_landscape.tflite selfie_segmenter_landscape.onnx
"""

import hashlib
import sys

import numpy as np
import onnx
import tflite
from onnx import TensorProto, helper, numpy_helper
from tflite.BuiltinOperator import BuiltinOperator
from tflite.TensorType import TensorType

OPSET = 17
OP_NAMES = {v: k for k, v in BuiltinOperator.__dict__.items() if not k.startswith("_")}
NUMPY_TYPES = {TensorType.FLOAT32: np.float32, TensorType.FLOAT16: np.float16, TensorType.INT32: np.int32}
# TFLite's builtin Padding enum (schema.fbs) and the C enum the custom op stores (TfLitePadding)
BUILTIN_SAME, BUILTIN_VALID = 0, 1
CUSTOM_SAME, CUSTOM_VALID = 1, 2


def fail(message):
    sys.exit(f"tflite_to_onnx: {message}")


def interpolation(size, new_size):
    """[new_size, size] matrix of TFLite's RESIZE_BILINEAR (half-pixel centres, clamped at the edges)."""
    matrix = np.zeros((new_size, size), dtype=np.float64)
    scale = size / new_size
    for j in range(new_size):
        source = max((j + 0.5) * scale - 0.5, 0.0)
        low = min(int(np.floor(source)), size - 1)
        high = min(low + 1, size - 1)
        fraction = source - np.floor(source)
        matrix[j, low] += 1.0 - fraction
        matrix[j, high] += fraction
    return matrix.astype(np.float32)


def same_pads(size, kernel, stride, dilation=1):
    """TensorFlow's SAME padding (the odd pixel goes after), as (before, after)."""
    effective = (kernel - 1) * dilation + 1
    out = -(-size // stride)
    total = max((out - 1) * stride + effective - size, 0)
    return total // 2, total - total // 2


class Converter:
    def __init__(self, data):
        self.model = tflite.Model.GetRootAsModel(data, 0)
        if self.model.SubgraphsLength() != 1:
            fail("expected exactly one subgraph")
        self.graph = self.model.Subgraphs(0)
        self.constants = {}  # tflite tensor index -> numpy array (fp32 or int32)
        self.nodes = []
        self.initializers = []

    def shape(self, index):
        return [int(d) for d in self.graph.Tensors(index).ShapeAsNumpy()]

    def name(self, index):
        return f"t{index}"

    def buffer(self, index):
        tensor = self.graph.Tensors(index)
        buffer = self.model.Buffers(tensor.Buffer())
        if buffer.DataLength() == 0:
            return None
        dtype = NUMPY_TYPES.get(tensor.Type())
        if dtype is None:
            fail(f"tensor {tensor.Name()} has unsupported type {tensor.Type()}")
        return np.frombuffer(buffer.DataAsNumpy().tobytes(), dtype=dtype).reshape(self.shape(index))

    def constant(self, index):
        if index not in self.constants:
            value = self.buffer(index)
            if value is None:
                fail(f"tensor {self.graph.Tensors(index).Name()} was expected to be a constant")
            self.constants[index] = value
        return self.constants[index]

    def initializer(self, name, array):
        self.initializers.append(numpy_helper.from_array(np.ascontiguousarray(array), name))
        return name

    def node(self, op_type, inputs, outputs, **attributes):
        self.nodes.append(helper.make_node(op_type, inputs, outputs, name=outputs[0], **attributes))

    def options(self, op, kind):
        table = op.BuiltinOptions()
        options = kind()
        options.Init(table.Bytes, table.Pos)
        return options

    def no_fused_activation(self, options, what):
        if options.FusedActivationFunction() != 0:
            fail(f"{what} with a fused activation is not handled")

    def convert(self):
        for j in range(self.graph.OperatorsLength()):
            op = self.graph.Operators(j)
            code = self.model.OperatorCodes(op.OpcodeIndex())
            builtin = max(code.BuiltinCode(), code.DeprecatedBuiltinCode())
            kind = OP_NAMES.get(builtin)
            if builtin == BuiltinOperator.CUSTOM:
                kind = "CUSTOM:" + code.CustomCode().decode()
            inputs = [int(i) for i in op.InputsAsNumpy()]
            outputs = [int(i) for i in op.OutputsAsNumpy()]
            handler = getattr(self, "op_" + kind.replace(":", "_").lower(), None)
            if handler is None:
                fail(f"operator {kind} is not handled")
            handler(op, inputs, outputs)

    # fp16 weights -> fp32 constants (folded, no node)
    def op_dequantize(self, op, inputs, outputs):
        self.constants[outputs[0]] = self.constant(inputs[0]).astype(np.float32)

    def op_conv_2d(self, op, inputs, outputs):
        options = self.options(op, tflite.Conv2DOptions)
        self.no_fused_activation(options, "CONV_2D")
        weights = self.constant(inputs[1])  # [O, kh, kw, I]
        self.conv(op, inputs, outputs, options, weights.transpose(0, 3, 1, 2), group=1)

    def op_depthwise_conv_2d(self, op, inputs, outputs):
        options = self.options(op, tflite.DepthwiseConv2DOptions)
        self.no_fused_activation(options, "DEPTHWISE_CONV_2D")
        if options.DepthMultiplier() != 1:
            fail("depthwise convolution with a depth multiplier is not handled")
        weights = self.constant(inputs[1])  # [1, kh, kw, C]
        channels = self.shape(inputs[0])[3]
        self.conv(op, inputs, outputs, options, weights.transpose(3, 0, 1, 2), group=channels)

    def conv(self, op, inputs, outputs, options, weights, group):
        _, height, width, _ = self.shape(inputs[0])
        kernel_h, kernel_w = weights.shape[2], weights.shape[3]
        strides = [options.StrideH(), options.StrideW()]
        dilations = [options.DilationHFactor(), options.DilationWFactor()]
        if options.Padding() == BUILTIN_SAME:
            top, bottom = same_pads(height, kernel_h, strides[0], dilations[0])
            left, right = same_pads(width, kernel_w, strides[1], dilations[1])
        elif options.Padding() == BUILTIN_VALID:
            top = bottom = left = right = 0
        else:
            fail("unknown padding")
        out = self.name(outputs[0])
        node_inputs = [self.name(inputs[0]), self.initializer(out + "_w", weights)]
        if len(inputs) > 2 and inputs[2] >= 0:
            node_inputs.append(self.initializer(out + "_b", self.constant(inputs[2])))
        self.node(
            "Conv",
            node_inputs,
            [out],
            kernel_shape=[kernel_h, kernel_w],
            strides=strides,
            dilations=dilations,
            pads=[top, left, bottom, right],
            group=group,
        )
        self.expect_shape(outputs[0], height, width, strides, top + bottom, left + right, kernel_h, kernel_w, dilations)

    def expect_shape(self, output, height, width, strides, pad_h, pad_w, kernel_h, kernel_w, dilations):
        out_h = (height + pad_h - ((kernel_h - 1) * dilations[0] + 1)) // strides[0] + 1
        out_w = (width + pad_w - ((kernel_w - 1) * dilations[1] + 1)) // strides[1] + 1
        if self.shape(output)[1:3] != [out_h, out_w]:
            fail(f"shape mismatch on {self.graph.Tensors(output).Name()}")

    # MediaPipe's custom op: a transposed convolution with bias; options are the raw C struct
    # TfLiteTransposeConvParams {TfLitePadding padding; int stride_width; int stride_height}
    def op_custom_convolution2dtransposebias(self, op, inputs, outputs):
        raw = bytes(op.CustomOptionsAsNumpy())
        padding, stride_w, stride_h = np.frombuffer(raw[:12], dtype="<i4")
        weights = self.constant(inputs[1])  # [O, kh, kw, I]
        bias = self.constant(inputs[2])
        _, height, width, _ = self.shape(inputs[0])
        _, out_h, out_w, _ = self.shape(outputs[0])
        kernel_h, kernel_w = weights.shape[1], weights.shape[2]
        if padding == CUSTOM_SAME:
            total_h = max((height - 1) * stride_h + kernel_h - out_h, 0)
            total_w = max((width - 1) * stride_w + kernel_w - out_w, 0)
        elif padding == CUSTOM_VALID:
            total_h = total_w = 0
        else:
            fail("unknown padding in Convolution2DTransposeBias")
        pads = [total_h // 2, total_w // 2, total_h - total_h // 2, total_w - total_w // 2]
        if (height - 1) * stride_h + kernel_h - total_h != out_h or (width - 1) * stride_w + kernel_w - total_w != out_w:
            fail("Convolution2DTransposeBias output shape does not follow from its options")
        out = self.name(outputs[0])
        self.node(
            "ConvTranspose",
            [
                self.name(inputs[0]),
                self.initializer(out + "_w", weights.transpose(3, 0, 1, 2)),  # [I, O, kh, kw]
                self.initializer(out + "_b", bias),
            ],
            [out],
            kernel_shape=[int(kernel_h), int(kernel_w)],
            strides=[int(stride_h), int(stride_w)],
            pads=[int(p) for p in pads],
        )

    def op_hard_swish(self, op, inputs, outputs):
        self.node("HardSwish", [self.name(inputs[0])], [self.name(outputs[0])])

    def op_relu(self, op, inputs, outputs):
        self.node("Relu", [self.name(inputs[0])], [self.name(outputs[0])])

    def op_logistic(self, op, inputs, outputs):
        self.node("Sigmoid", [self.name(inputs[0])], [self.name(outputs[0])])

    def binary(self, op_type, op, inputs, outputs, options_kind):
        self.no_fused_activation(self.options(op, options_kind), op_type)
        for index in inputs:
            if index in self.constants or self.buffer(index) is not None:
                fail(f"{op_type} with a constant operand is not handled")
            if len(self.shape(index)) != 4:
                fail(f"{op_type} on a tensor of rank other than 4 is not handled")
        self.node(op_type, [self.name(i) for i in inputs], [self.name(outputs[0])])

    def op_add(self, op, inputs, outputs):
        self.binary("Add", op, inputs, outputs, tflite.AddOptions)

    def op_mul(self, op, inputs, outputs):
        self.binary("Mul", op, inputs, outputs, tflite.MulOptions)

    def global_pool(self, inputs, outputs):
        if self.shape(outputs[0])[1:3] != [1, 1]:
            fail("only global pooling is handled")
        self.node("GlobalAveragePool", [self.name(inputs[0])], [self.name(outputs[0])])

    def op_average_pool_2d(self, op, inputs, outputs):
        options = self.options(op, tflite.Pool2DOptions)
        self.no_fused_activation(options, "AVERAGE_POOL_2D")
        _, height, width, _ = self.shape(inputs[0])
        if (options.FilterHeight(), options.FilterWidth()) != (height, width):
            fail("only an AVERAGE_POOL_2D over the whole map is handled")
        self.global_pool(inputs, outputs)

    def op_mean(self, op, inputs, outputs):
        axes = sorted(int(a) for a in self.constant(inputs[1]).reshape(-1))
        if axes != [1, 2] or not self.options(op, tflite.ReducerOptions).KeepDims():
            fail("only MEAN over height and width keeping the dimensions is handled")
        self.global_pool(inputs, outputs)

    def op_resize_bilinear(self, op, inputs, outputs):
        # as two matrix products, out = U_h · x · U_wᵀ with TFLite's interpolation weights: tract runs that in
        # about 0.7 ms for the three upsamplings where its own Resize took 1.8 ms (docs/MODELO-SEGMENTACAO.md)
        options = self.options(op, tflite.ResizeBilinearOptions)
        if options.AlignCorners() or not options.HalfPixelCenters():
            fail("only RESIZE_BILINEAR with half-pixel centres is handled")
        new_h, new_w = (int(v) for v in self.constant(inputs[1]))
        _, height, width, _ = self.shape(inputs[0])
        out = self.name(outputs[0])
        along_w = self.initializer(out + "_uw", interpolation(width, new_w).T)  # [W, new W]
        along_h = self.initializer(out + "_uh", interpolation(height, new_h))  # [new H, H]
        self.node("MatMul", [self.name(inputs[0]), along_w], [out + "_w"])
        self.node("MatMul", [along_h, out + "_w"], [out])

    def build(self, source_sha256):
        self.convert()
        (input_index,) = [int(i) for i in self.graph.InputsAsNumpy()]
        (output_index,) = [int(i) for i in self.graph.OutputsAsNumpy()]
        _, height, width, channels = self.shape(input_index)
        if channels != 3 or self.shape(output_index) != [1, height, width, 1]:
            fail("unexpected input/output shapes")
        # the graph's own names become the public ones; [1, H, W, 1] and [1, 1, H, W] share memory order
        for node in self.nodes:
            node.input[:] = ["input" if n == self.name(input_index) else n for n in node.input]
            node.output[:] = ["mask" if n == self.name(output_index) else n for n in node.output]
            if node.name == self.name(output_index):
                node.name = "mask"
        graph = helper.make_graph(
            self.nodes,
            "selfie_segmenter",
            [helper.make_tensor_value_info("input", TensorProto.FLOAT, [1, 3, height, width])],
            [helper.make_tensor_value_info("mask", TensorProto.FLOAT, [1, 1, height, width])],
            self.initializers,
        )
        model = helper.make_model(
            graph,
            producer_name="kalango-cast tflite_to_onnx.py",
            opset_imports=[helper.make_opsetid("", OPSET)],
            doc_string=(
                "MediaPipe selfie segmenter (Google, Apache-2.0), converted from the TFLite file with SHA-256 "
                f"{source_sha256}: NCHW, fp32. Input: RGB in [0, 1]. Output: person probability in [0, 1]."
            ),
        )
        model.ir_version = 8
        onnx.checker.check_model(model, full_check=True)
        return model


def main():
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    source, target = sys.argv[1], sys.argv[2]
    data = open(source, "rb").read()
    source_sha256 = hashlib.sha256(data).hexdigest()
    model = Converter(data).build(source_sha256)
    onnx.save(model, target)
    converted = hashlib.sha256(open(target, "rb").read()).hexdigest()
    print(f"{source}: sha256 {source_sha256}")
    print(f"{target}: sha256 {converted}, {len(model.graph.node)} nodes")


if __name__ == "__main__":
    main()
