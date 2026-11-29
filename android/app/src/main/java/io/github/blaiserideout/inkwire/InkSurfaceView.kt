package io.github.blaiserideout.inkwire

import android.annotation.SuppressLint
import android.content.Context
import android.os.Build
import android.view.InputDevice
import android.view.MotionEvent
import android.view.SurfaceView

/** Full-screen SurfaceView that forwards every pointer event, unbuffered, to [InputCapture]. */
class InkSurfaceView(context: Context) : SurfaceView(context) {
    var input: InputCapture? = null

    init {
        isFocusable = true
        isFocusableInTouchMode = true
    }

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        // Deliver pointer events as they arrive instead of batching them to vsync.
        if (Build.VERSION.SDK_INT >= 30) requestUnbufferedDispatch(InputDevice.SOURCE_CLASS_POINTER)
    }

    @SuppressLint("ClickableViewAccessibility")
    override fun onTouchEvent(event: MotionEvent): Boolean {
        if (Build.VERSION.SDK_INT < 30 && event.actionMasked == MotionEvent.ACTION_DOWN) requestUnbufferedDispatch(event)
        return input?.onMotionEvent(event) ?: false
    }

    override fun onHoverEvent(event: MotionEvent): Boolean = input?.onMotionEvent(event) ?: false

    override fun onGenericMotionEvent(event: MotionEvent): Boolean {
        // Pen button press/release while hovering arrives here.
        if (event.actionMasked == MotionEvent.ACTION_BUTTON_PRESS || event.actionMasked == MotionEvent.ACTION_BUTTON_RELEASE)
            return input?.onMotionEvent(event) ?: false
        return super.onGenericMotionEvent(event)
    }
}
