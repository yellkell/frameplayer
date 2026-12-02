# FramePlayer how-to

Three short guides: [update FramePlayer](#update-frameplayer),
[send videos over Wi-Fi](#send-videos-over-wi-fi) and
[convert 10-bit videos to 8-bit](#convert-10-bit-videos-to-8-bit).

## Update FramePlayer

1. Open **Settings › Updates**.
2. Press **Check now**.
3. If a new version is listed, press **Download and install**.
4. When it says the version is installed, press **Quit now** and start
   FramePlayer again from your Steam library.

![Settings › Updates](images/updates.png)

Your library and settings are kept. With **Check for updates at start**
on, step 2 happens by itself each time FramePlayer starts.

## Send videos over Wi-Fi

Needs FramePlayer 0.3.0-alpha.21 or later, and the headset and your
computer or phone on the same Wi-Fi.

1. In the headset, open **Settings › Library** and turn on **Send videos
   from a computer or phone**. It shows an address and a two-digit code.

   ![Wi-Fi upload in the headset](images/wifi-upload-headset.png)

2. On your computer or phone, type that address into a browser (or scan
   the QR code) and enter the code.
3. Drop your videos on the page. Each one shows its progress and appears
   in FramePlayer's library when it is done.

   ![The upload page in a browser](images/wifi-upload-page.png)

Keep the headset on and FramePlayer open until everything is sent.

- Videos are saved in the headset's **Videos** folder. With a microSD card
  or USB drive in, turn on **Save on the microSD card or USB drive** to
  send them there instead.
- **Delete** on the page removes a video from the headset.
- Subtitle files (`.srt`, `.ass`, `.vtt`) can be sent the same way.

## Convert 10-bit videos to 8-bit

The Frame plays 8-bit H.264 and HEVC (H.265) smoothly, up to 8K. 10-bit
HEVC stutters, and the control bar tells you so:

![The 10-bit notice on the control bar](images/10bit-notice.png)

Convert such a video once on a PC and it plays smoothly. Keep the tags in
its name (`_180_LR`, `_FISHEYE190`, `_alpha` and so on) so FramePlayer
still knows its format.

### With ffmpeg

Install [ffmpeg](https://ffmpeg.org/download.html) (Windows:
`winget install ffmpeg`), then run one of these in the video's folder,
with your file's name in place of `video.mp4`.

With an NVIDIA graphics card (fast):

```
ffmpeg -hwaccel cuda -i video.mp4 -map 0:v:0 -map 0:a? -c:v hevc_nvenc -preset p5 -profile:v main -pix_fmt yuv420p -rc vbr -cq 20 -b:v 0 -tag:v hvc1 -c:a copy -movflags +faststart video_8bit.mp4
```

Any PC (slower):

```
ffmpeg -i video.mp4 -map 0:v:0 -map 0:a? -c:v libx265 -preset fast -crf 20 -profile:v main -pix_fmt yuv420p -tag:v hvc1 -c:a copy -movflags +faststart video_8bit.mp4
```

### With HandBrake

1. Open the video in [HandBrake](https://handbrake.fr).
2. **Video** tab: pick the **H.265** encoder for your graphics card
   (NVEnc, AMD VCE or Intel QSV), not one marked 10-bit. Constant Quality
   about 20, framerate Same as source.
3. **Dimensions** tab: set Cropping to **None** (automatic cropping cuts
   into side-by-side VR pictures).
4. **Audio** tab: choose Passthru.
5. Press **Start Encode**.

Then send the new file to the headset [over Wi-Fi](#send-videos-over-wi-fi).

More detail on all of this is in the [user guide](USER-GUIDE.md).
