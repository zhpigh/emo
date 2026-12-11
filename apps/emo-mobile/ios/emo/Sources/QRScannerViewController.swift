import AVFoundation
import UIKit

/// Apple-native full-screen QR code scanner for `emo-pair://v1?...` and LAN desktop endpoints.
///
/// Validates scanned `emo-pair://v1?...` payloads immediately through the linked Rust
/// `emo_mobile_parse_pairing_uri()` C-ABI function before returning to the WebView.
final class QRScannerViewController: UIViewController, AVCaptureMetadataOutputObjectsDelegate {
    var onResult: ((String?) -> Void)?

    private let captureSession = AVCaptureSession()
    private var previewLayer: AVCaptureVideoPreviewLayer?
    private var didDeliver = false
    private var torchEnabled = false

    private let statusPill = UILabel()
    private let torchButton = UIButton(type: .system)
    private let reticleLayer = CAShapeLayer()
    private let dimMaskLayer = CAShapeLayer()

    override var preferredStatusBarStyle: UIStatusBarStyle { .lightContent }

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = UIColor(red: 0x11 / 255.0, green: 0x14 / 255.0, blue: 0x17 / 255.0, alpha: 1.0)
        configureCameraAuthorization()
        buildOverlayChrome()
    }

    override func viewDidLayoutSubviews() {
        super.viewDidLayoutSubviews()
        previewLayer?.frame = view.bounds
        updateReticleGeometry()
    }

    override func viewWillDisappear(_ animated: Bool) {
        super.viewWillDisappear(animated)
        stopSession()
    }

    private func configureCameraAuthorization() {
        switch AVCaptureDevice.authorizationStatus(for: .video) {
        case .authorized:
            setupCaptureSession()
        case .notDetermined:
            AVCaptureDevice.requestAccess(for: .video) { [weak self] granted in
                DispatchQueue.main.async {
                    if granted {
                        self?.setupCaptureSession()
                    } else {
                        self?.showUnavailableBanner("请在 iOS 设置中允许 emo 使用相机以扫描配对二维码")
                    }
                }
            }
        default:
            showUnavailableBanner("相机权限未开启，请前往 设置 → emo 开启相机权限")
        }
    }

    private func setupCaptureSession() {
        guard let device = AVCaptureDevice.default(.builtInWideAngleCamera, for: .video, position: .back),
              let input = try? AVCaptureDeviceInput(device: device),
              captureSession.canAddInput(input) else {
            showUnavailableBanner("当前设备无可用后置摄像头（模拟器请使用局域网直连或粘贴 URI）")
            return
        }

        captureSession.addInput(input)

        let metadataOutput = AVCaptureMetadataOutput()
        guard captureSession.canAddOutput(metadataOutput) else {
            showUnavailableBanner("无法初始化二维码识别器")
            return
        }
        captureSession.addOutput(metadataOutput)
        metadataOutput.setMetadataObjectsDelegate(self, queue: DispatchQueue.main)
        metadataOutput.metadataObjectTypes = [.qr]

        let preview = AVCaptureVideoPreviewLayer(session: captureSession)
        preview.videoGravity = .resizeAspectFill
        preview.frame = view.bounds
        view.layer.insertSublayer(preview, at: 0)
        previewLayer = preview

        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            self?.captureSession.startRunning()
        }
    }

    private func stopSession() {
        if captureSession.isRunning {
            DispatchQueue.global(qos: .userInitiated).async { [weak self] in
                self?.captureSession.stopRunning()
            }
        }
        setTorch(false)
    }

    private func buildOverlayChrome() {
        dimMaskLayer.fillRule = .evenOdd
        dimMaskLayer.fillColor = UIColor.black.withAlphaComponent(0.56).cgColor
        view.layer.addSublayer(dimMaskLayer)

        reticleLayer.fillColor = UIColor.clear.cgColor
        reticleLayer.strokeColor = UIColor(red: 0x10 / 255.0, green: 0xB9 / 255.0, blue: 0x81 / 255.0, alpha: 1.0).cgColor
        reticleLayer.lineWidth = 4.0
        reticleLayer.lineCap = .round
        reticleLayer.lineJoin = .round
        view.layer.addSublayer(reticleLayer)

        // Top controls bar
        let cancelBtn = UIButton(type: .system)
        cancelBtn.setTitle("取消", for: .normal)
        cancelBtn.titleLabel?.font = .systemFont(ofSize: 16, weight: .semibold)
        cancelBtn.tintColor = .white
        cancelBtn.backgroundColor = UIColor.white.withAlphaComponent(0.16)
        cancelBtn.layer.cornerRadius = 18
        cancelBtn.contentEdgeInsets = UIEdgeInsets(top: 7, left: 16, bottom: 7, right: 16)
        cancelBtn.translatesAutoresizingMaskIntoConstraints = false
        cancelBtn.addTarget(self, action: #selector(handleCancel), for: .touchUpInside)

        torchButton.setImage(UIImage(systemName: "flashlight.off.fill"), for: .normal)
        torchButton.tintColor = .white
        torchButton.backgroundColor = UIColor.white.withAlphaComponent(0.16)
        torchButton.layer.cornerRadius = 18
        torchButton.translatesAutoresizingMaskIntoConstraints = false
        torchButton.addTarget(self, action: #selector(handleTorchToggle), for: .touchUpInside)

        let titleLabel = UILabel()
        titleLabel.text = "扫描 emo 配对二维码"
        titleLabel.textColor = .white
        titleLabel.font = .systemFont(ofSize: 18, weight: .semibold)
        titleLabel.textAlignment = .center
        titleLabel.translatesAutoresizingMaskIntoConstraints = false

        let subLabel = UILabel()
        subLabel.text = "X25519 + ChaCha20-Poly1305 端到端加密 · 正文零落盘"
        subLabel.textColor = UIColor.white.withAlphaComponent(0.75)
        subLabel.font = .systemFont(ofSize: 12.5, weight: .medium)
        subLabel.textAlignment = .center
        subLabel.numberOfLines = 2
        subLabel.translatesAutoresizingMaskIntoConstraints = false

        statusPill.text = "将电脑端 emo 显示的二维码对准取景框"
        statusPill.textColor = .white
        statusPill.font = .systemFont(ofSize: 13, weight: .medium)
        statusPill.textAlignment = .center
        statusPill.numberOfLines = 0
        statusPill.backgroundColor = UIColor.black.withAlphaComponent(0.55)
        statusPill.layer.cornerRadius = 14
        statusPill.layer.masksToBounds = true
        statusPill.translatesAutoresizingMaskIntoConstraints = false

        view.addSubview(cancelBtn)
        view.addSubview(torchButton)
        view.addSubview(titleLabel)
        view.addSubview(subLabel)
        view.addSubview(statusPill)

        NSLayoutConstraint.activate([
            cancelBtn.topAnchor.constraint(equalTo: view.safeAreaLayoutGuide.topAnchor, constant: 12),
            cancelBtn.leadingAnchor.constraint(equalTo: view.leadingAnchor, constant: 18),
            cancelBtn.heightAnchor.constraint(equalToConstant: 36),

            torchButton.topAnchor.constraint(equalTo: view.safeAreaLayoutGuide.topAnchor, constant: 12),
            torchButton.trailingAnchor.constraint(equalTo: view.trailingAnchor, constant: -18),
            torchButton.widthAnchor.constraint(equalToConstant: 40),
            torchButton.heightAnchor.constraint(equalToConstant: 36),

            titleLabel.centerXAnchor.constraint(equalTo: view.centerXAnchor),
            titleLabel.topAnchor.constraint(equalTo: cancelBtn.bottomAnchor, constant: 24),

            subLabel.centerXAnchor.constraint(equalTo: view.centerXAnchor),
            subLabel.topAnchor.constraint(equalTo: titleLabel.bottomAnchor, constant: 6),
            subLabel.leadingAnchor.constraint(greaterThanOrEqualTo: view.leadingAnchor, constant: 24),
            subLabel.trailingAnchor.constraint(lessThanOrEqualTo: view.trailingAnchor, constant: -24),

            statusPill.centerXAnchor.constraint(equalTo: view.centerXAnchor),
            statusPill.bottomAnchor.constraint(equalTo: view.safeAreaLayoutGuide.bottomAnchor, constant: -36),
            statusPill.leadingAnchor.constraint(greaterThanOrEqualTo: view.leadingAnchor, constant: 24),
            statusPill.trailingAnchor.constraint(lessThanOrEqualTo: view.trailingAnchor, constant: -24),
            statusPill.heightAnchor.constraint(greaterThanOrEqualToConstant: 36)
        ])
    }

    private func updateReticleGeometry() {
        let side = min(view.bounds.width, view.bounds.height) * 0.68
        let rect = CGRect(
            x: (view.bounds.width - side) / 2.0,
            y: (view.bounds.height - side) / 2.0,
            width: side,
            height: side
        )

        let fullPath = UIBezierPath(rect: view.bounds)
        let cutout = UIBezierPath(roundedRect: rect, cornerRadius: 20)
        fullPath.append(cutout)
        dimMaskLayer.path = fullPath.cgPath

        let corner: CGFloat = 28
        let rPath = UIBezierPath()
        // Top-left
        rPath.move(to: CGPoint(x: rect.minX, y: rect.minY + corner))
        rPath.addLine(to: CGPoint(x: rect.minX, y: rect.minY + 12))
        rPath.addQuadCurve(to: CGPoint(x: rect.minX + 12, y: rect.minY), controlPoint: CGPoint(x: rect.minX, y: rect.minY))
        rPath.addLine(to: CGPoint(x: rect.minX + corner, y: rect.minY))
        // Top-right
        rPath.move(to: CGPoint(x: rect.maxX - corner, y: rect.minY))
        rPath.addLine(to: CGPoint(x: rect.maxX - 12, y: rect.minY))
        rPath.addQuadCurve(to: CGPoint(x: rect.maxX, y: rect.minY + 12), controlPoint: CGPoint(x: rect.maxX, y: rect.minY))
        rPath.addLine(to: CGPoint(x: rect.maxX, y: rect.minY + corner))
        // Bottom-right
        rPath.move(to: CGPoint(x: rect.maxX, y: rect.maxY - corner))
        rPath.addLine(to: CGPoint(x: rect.maxX, y: rect.maxY - 12))
        rPath.addQuadCurve(to: CGPoint(x: rect.maxX - 12, y: rect.maxY), controlPoint: CGPoint(x: rect.maxX, y: rect.maxY))
        rPath.addLine(to: CGPoint(x: rect.maxX - corner, y: rect.maxY))
        // Bottom-left
        rPath.move(to: CGPoint(x: rect.minX + corner, y: rect.maxY))
        rPath.addLine(to: CGPoint(x: rect.minX + 12, y: rect.maxY))
        rPath.addQuadCurve(to: CGPoint(x: rect.minX, y: rect.maxY - 12), controlPoint: CGPoint(x: rect.minX, y: rect.maxY))
        rPath.addLine(to: CGPoint(x: rect.minX, y: rect.maxY - corner))

        reticleLayer.path = rPath.cgPath
    }

    private func showUnavailableBanner(_ message: String) {
        statusPill.text = "  \(message)  "
    }

    private func setTorch(_ on: Bool) {
        guard let device = AVCaptureDevice.default(for: .video), device.hasTorch else { return }
        do {
            try device.lockForConfiguration()
            device.torchMode = on ? .on : .off
            device.unlockForConfiguration()
            torchEnabled = on
            torchButton.setImage(UIImage(systemName: on ? "flashlight.on.fill" : "flashlight.off.fill"), for: .normal)
            torchButton.backgroundColor = on
                ? UIColor(red: 0x10 / 255.0, green: 0xB9 / 255.0, blue: 0x81 / 255.0, alpha: 0.85)
                : UIColor.white.withAlphaComponent(0.16)
        } catch {}
    }

    @objc private func handleTorchToggle() {
        UIImpactFeedbackGenerator(style: .light).impactOccurred()
        setTorch(!torchEnabled)
    }

    @objc private func handleCancel() {
        guard !didDeliver else { return }
        didDeliver = true
        stopSession()
        dismiss(animated: true) { [weak self] in
            self?.onResult?(nil)
        }
    }

    func metadataOutput(
        _ output: AVCaptureMetadataOutput,
        didOutput metadataObjects: [AVMetadataObject],
        from connection: AVCaptureConnection
    ) {
        guard !didDeliver,
              let obj = metadataObjects.first as? AVMetadataMachineReadableCodeObject,
              let value = obj.stringValue?.trimmingCharacters(in: .whitespacesAndNewlines),
              !value.isEmpty else { return }

        // Validate emo-pair://v1?... directly through linked Rust emo_mobile_parse_pairing_uri().
        if value.hasPrefix("emo-pair://") {
            let checkJson = EmoRustBridge.shared.parsePairingURI(value)
            if let data = checkJson.data(using: .utf8),
               let parsed = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
               (parsed["ok"] as? Bool) != true {
                let errMsg = (parsed["error"] as? [String: Any])?["message"] as? String ?? "无效的配对二维码"
                statusPill.text = "  \(errMsg)  "
                UINotificationFeedbackGenerator().notificationOccurred(.warning)
                return
            }
        } else if !(value.hasPrefix("http://") || value.hasPrefix("https://")) {
            statusPill.text = "  请扫描 emo-pair://v1 配对二维码  "
            return
        }

        didDeliver = true
        UINotificationFeedbackGenerator().notificationOccurred(.success)
        stopSession()
        dismiss(animated: true) { [weak self] in
            self?.onResult?(value)
        }
    }
}
