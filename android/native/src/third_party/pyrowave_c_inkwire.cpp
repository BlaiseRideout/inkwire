// PyroWave's C API (pyrowave_c.cpp, built as is) plus two entry points that
// let Inkwire record many decodes into its own command buffers safely.
//
// Why: pyrowave_decoder_decode_gpu_buffer() moves Granite to its next frame
// context on every call. Granite keeps only two, and with a borrowed command
// buffer (ours, submitted later) it has no fence to wait on, so the third
// decode of a frame recycled the staging memory and descriptor sets the first
// one still needed: regions showed another region's pixels or garbage. Here
// the frame context advances once per compositor slot instead, after that
// slot's fence was waited, with one context per slot.
#include "pyrowave_c.cpp"

extern "C" {

PYROWAVE_PUBLIC_API void inkwire_pyrowave_device_init_frame_contexts(pyrowave_device device, unsigned count) {
    device->device.init_frame_contexts(count);
}

// Call once per compositor slot, before its first decode, after the slot's
// previous submission is known to have finished.
PYROWAVE_PUBLIC_API void inkwire_pyrowave_device_next_frame(pyrowave_device device) {
    Util::register_thread_index(0);
    device->device.next_frame_context();
}

// pyrowave_decoder_decode_gpu_buffer() for a command buffer set with
// pyrowave_device_set_command_buffer(), without advancing the frame context.
PYROWAVE_PUBLIC_API pyrowave_result inkwire_pyrowave_decoder_record(pyrowave_decoder decoder,
                                                                    const pyrowave_gpu_buffers *buffers) {
    if (!decoder->pyro_device->cmd) return PYROWAVE_ERROR_INVALID_ARGUMENT;
    if (decoder->fragment_path && decoder->ycbcr_scaling_factor != 1.0f) return PYROWAVE_ERROR_NOT_IMPLEMENTED;
    Util::register_thread_index(0);
    Util::set_thread_logging_interface(&null_logger);
    auto *device = decoder->device;

    WrappedViewBuffers views = {};
    if (!views.wrap(device, buffers,
                    decoder->fragment_path ? VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT : VK_IMAGE_USAGE_STORAGE_BIT))
        return PYROWAVE_ERROR_OUT_OF_HOST_MEMORY;
    views.range_scale = decoder->ycbcr_scaling_factor;

    auto cmd = device->request_borrowed_command_buffer(decoder->pyro_device->cmd);
    bool ok = decoder->decoder.decode(*cmd, views);
    device->submit_discard(cmd);
    // As in pyrowave_decoder_decode_gpu_buffer: lets Granite flush what it
    // queued (image views) before the context moves on.
    device->submit_external(decoder->pyro_device->queue_type);
    return ok ? PYROWAVE_SUCCESS : PYROWAVE_ERROR_INVALID_ARGUMENT;
}

}  // extern "C"
