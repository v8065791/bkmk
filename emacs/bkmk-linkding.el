;;; bkmk-linkding.el --- Linkding bookmarks in an Elfeed-style UI -*- lexical-binding: t; -*-

;; Copyright (C) 2026
;; Author: bkmk contributors
;; Version: 0.1.0
;; Package-Requires: ((emacs "29.1"))
;; Keywords: bookmarks, hypermedia
;; URL: https://github.com/v8065791/bkmk

;;; Commentary:

;; Browse and edit a Linkding collection in a three-pane, Elfeed-style UI.
;; Linkding tags prefixed with `bkmk-linkding-folder-prefix' represent nested
;; folders exactly as they do in the bkmk terminal client.

;;; Code:

(require 'auth-source)
(require 'cl-lib)
(require 'json)
(require 'seq)
(require 'subr-x)
(require 'tabulated-list)
(require 'url)
(require 'url-http)

(defgroup bkmk-linkding nil
  "Browse Linkding bookmarks from Emacs."
  :group 'applications
  :prefix "bkmk-linkding-")

(defcustom bkmk-linkding-url "http://localhost:9090"
  "Base URL of the Linkding server."
  :type 'string
  :group 'bkmk-linkding)

(defcustom bkmk-linkding-auth-host nil
  "Auth-source host containing the Linkding API token.
When nil, derive the host from `bkmk-linkding-url'.  Store the token as the
password; the login name is ignored."
  :type '(choice (const :tag "Derive from URL" nil) string)
  :group 'bkmk-linkding)

(defcustom bkmk-linkding-bkmk-config-file
  (expand-file-name "bkmk/config"
                    (or (getenv "XDG_DATA_HOME") "~/.local/share"))
  "Fallback bkmk config file from which to reuse the API token.
Auth-source takes precedence.  Set this to nil to require auth-source."
  :type '(choice (const :tag "Do not reuse bkmk config" nil) file)
  :group 'bkmk-linkding)

(defcustom bkmk-linkding-folder-prefix "folder."
  "Reserved Linkding tag prefix used for folder paths."
  :type 'string
  :group 'bkmk-linkding)

(defcustom bkmk-linkding-page-size 100
  "Number of bookmarks requested per API page."
  :type 'integer
  :group 'bkmk-linkding)

(defcustom bkmk-linkding-preview-images t
  "When non-nil, display Linkding preview images when available."
  :type 'boolean
  :group 'bkmk-linkding)

(defface bkmk-linkding-folder-face
  '((t :inherit font-lock-keyword-face))
  "Face used for folders."
  :group 'bkmk-linkding)

(defface bkmk-linkding-tag-face
  '((t :inherit font-lock-constant-face))
  "Face used for tags."
  :group 'bkmk-linkding)

(cl-defstruct (bkmk-linkding-bookmark
               (:constructor bkmk-linkding--bookmark-create))
  id url title description tags preview-url)

(defvar bkmk-linkding--bookmarks nil)
(defvar bkmk-linkding--filter 'all)
(defvar bkmk-linkding--filter-value nil)
(defvar bkmk-linkding--tag-folder-scope nil)
(defvar bkmk-linkding--expanded-folders nil)
(defvar bkmk-linkding--last-deleted nil)
(defvar bkmk-linkding--layout nil)
(defvar-local bkmk-linkding--preview-bookmark nil)

(defconst bkmk-linkding--sidebar-buffer "*bkmk folders*")
(defconst bkmk-linkding--list-buffer "*bkmk linkding*")
(defconst bkmk-linkding--preview-buffer "*bkmk preview*")

(defvar-keymap bkmk-linkding--sidebar-row-map
  "<mouse-1>" #'bkmk-linkding-sidebar-click)

(defun bkmk-linkding--origin ()
  "Return the normalized configured server origin."
  (replace-regexp-in-string "/api/?\\'\\|/\\'" "" bkmk-linkding-url))

(defun bkmk-linkding--api-url (path)
  "Return a Linkding API URL for PATH."
  (concat (bkmk-linkding--origin) "/api/" (string-remove-prefix "/" path)))

(defun bkmk-linkding--auth-port ()
  "Return the configured server's explicit or default port."
  (let ((url (url-generic-parse-url bkmk-linkding-url)))
    (or (url-port url) (if (equal (url-type url) "https") 443 80))))

(defun bkmk-linkding--token ()
  "Return the Linkding token from auth-source."
  (let* ((url (url-generic-parse-url bkmk-linkding-url))
         (host (or bkmk-linkding-auth-host (url-host url)))
         (found (car (auth-source-search :host host
                                         :port (bkmk-linkding--auth-port)
                                         :max 1
                                         :require '(:secret))))
         (secret (plist-get found :secret)))
    (or (and secret (if (functionp secret) (funcall secret) secret))
        (bkmk-linkding--token-from-bkmk-config)
        (user-error "No Linkding token in auth-source for %s:%s or bkmk config"
                    host (bkmk-linkding--auth-port)))))

(defun bkmk-linkding--token-from-bkmk-config ()
  "Return the token from a private bkmk config file, or nil."
  (when (and bkmk-linkding-bkmk-config-file
             (file-readable-p bkmk-linkding-bkmk-config-file))
    (let ((modes (file-modes bkmk-linkding-bkmk-config-file)))
      (when (and modes (/= 0 (logand modes #o077)))
        (error "Refusing bkmk config readable by group or others")))
    (with-temp-buffer
      (insert-file-contents bkmk-linkding-bkmk-config-file)
      (goto-char (point-min))
      (when (re-search-forward "^linkding_token=\\(.+\\)$" nil t)
        (string-trim (match-string-no-properties 1))))))

(defun bkmk-linkding--same-origin-p (url)
  "Return non-nil when URL has the configured server origin."
  (let ((left (url-generic-parse-url url))
        (right (url-generic-parse-url bkmk-linkding-url)))
    (and (equal (url-type left) (url-type right))
         (equal (url-host left) (url-host right))
         (= (or (url-port left) (if (equal (url-type left) "https") 443 80))
            (or (url-port right) (if (equal (url-type right) "https") 443 80))))))

(defun bkmk-linkding--request (method url &optional payload)
  "Send METHOD to URL with optional JSON PAYLOAD and return decoded JSON."
  (unless (bkmk-linkding--same-origin-p url)
    (error "Refusing cross-origin Linkding request: %s" url))
  (let ((url-request-method method)
        (url-request-extra-headers
         `(("Authorization" . ,(concat "Token " (bkmk-linkding--token)))
           ("Accept" . "application/json")
           ,@(when payload '(("Content-Type" . "application/json")))))
        (url-request-data (and payload (encode-coding-string
                                        (json-serialize payload) 'utf-8))))
    (with-current-buffer (or (url-retrieve-synchronously url t t 30)
                             (error "Linkding request timed out"))
      (unwind-protect
          (let ((status (or (and (boundp 'url-http-response-status)
                                 url-http-response-status)
                            0)))
            (unless (and (>= status 200) (< status 300))
              (error "Linkding returned HTTP %s for %s" status method))
            (if (or (= status 204) (= (point-max) (point-min)))
                nil
              (goto-char (point-min))
              (unless (re-search-forward "\r?\n\r?\n" nil t)
                (error "Malformed HTTP response from Linkding"))
              (if (eobp) nil
                (json-parse-buffer :object-type 'alist
                                   :array-type 'list
                                   :null-object nil
                                   :false-object nil))))
        (kill-buffer (current-buffer))))))

(defun bkmk-linkding--field (object name)
  "Read NAME from JSON alist OBJECT."
  (alist-get name object))

(defun bkmk-linkding--from-json (object)
  "Convert Linkding JSON OBJECT into a bookmark."
  (let* ((title (bkmk-linkding--field object 'title))
         (website-title (bkmk-linkding--field object 'website_title))
         (description (bkmk-linkding--field object 'description))
         (website-description (bkmk-linkding--field object 'website_description)))
    (bkmk-linkding--bookmark-create
     :id (bkmk-linkding--field object 'id)
     :url (or (bkmk-linkding--field object 'url) "")
     :title (if (string-empty-p (or title "")) (or website-title "") title)
     :description (if (string-empty-p (or description ""))
                      (or website-description "") description)
     :tags (or (bkmk-linkding--field object 'tag_names) nil)
     :preview-url (bkmk-linkding--field object 'preview_image_url))))

(defun bkmk-linkding--fetch-all (&optional query)
  "Fetch all bookmarks, optionally restricted by server QUERY."
  (let* ((suffix (if query (concat "&q=" (url-hexify-string query)) ""))
         (next (bkmk-linkding--api-url
                (format "bookmarks/?limit=%d&offset=0%s"
                        bkmk-linkding-page-size suffix)))
         result)
    (while next
      (let ((page (bkmk-linkding--request "GET" next)))
        (setq result (nconc result
                            (mapcar #'bkmk-linkding--from-json
                                    (bkmk-linkding--field page 'results))))
        (setq next (bkmk-linkding--field page 'next))
        (when (and next (not (bkmk-linkding--same-origin-p next)))
          (error "Linkding returned cross-origin pagination URL"))))
    result))

(defun bkmk-linkding--folder-tag-p (tag)
  "Return non-nil when TAG encodes a bkmk folder."
  (string-prefix-p bkmk-linkding-folder-prefix tag))

(defun bkmk-linkding--folder-path (bookmark)
  "Return BOOKMARK's deepest encoded folder path, or nil."
  (let ((paths (delq nil (mapcar
                          (lambda (tag)
                            (when (bkmk-linkding--folder-tag-p tag)
                              (split-string
                               (string-remove-prefix bkmk-linkding-folder-prefix tag)
                               "\\." t)))
                          (bkmk-linkding-bookmark-tags bookmark)))))
    (car (sort paths (lambda (a b) (> (length a) (length b)))))))

(defun bkmk-linkding--user-tags (bookmark)
  "Return BOOKMARK tags excluding reserved folder tags."
  (seq-remove #'bkmk-linkding--folder-tag-p
              (bkmk-linkding-bookmark-tags bookmark)))

(defun bkmk-linkding--slug-segment (text)
  "Encode TEXT like bkmk's Linkding folder codec."
  (let* ((down (downcase (string-trim text)))
         (hyphenated (replace-regexp-in-string "[[:space:]]+" "-" down))
         (safe (replace-regexp-in-string "[^[:alnum:]_-]" "_" hyphenated)))
    (replace-regexp-in-string "[-_]+\\'\\|\\`[-_]+" "" safe)))

(defun bkmk-linkding--encode-folder (path)
  "Encode folder PATH as a reserved Linkding tag."
  (when path
    (let ((segments (mapcar #'bkmk-linkding--slug-segment path)))
      (when (seq-some #'string-empty-p segments)
        (user-error "Folder path contains an empty segment"))
      (concat bkmk-linkding-folder-prefix (string-join segments ".")))))

(defun bkmk-linkding--all-folders ()
  "Return every folder path, including inferred parents."
  (let (paths)
    (dolist (bookmark bkmk-linkding--bookmarks)
      (let ((path (bkmk-linkding--folder-path bookmark)))
        (dotimes (index (length path))
          (cl-pushnew (seq-take path (1+ index)) paths :test #'equal))))
    (sort paths (lambda (a b) (string-lessp (string-join a "/")
                                          (string-join b "/"))))))

(defun bkmk-linkding--bookmarks-in-scope ()
  "Return bookmarks in the current folder scope."
  (cond
   ((eq bkmk-linkding--tag-folder-scope 'unfiled)
    (seq-filter (lambda (bookmark)
                  (null (bkmk-linkding--folder-path bookmark)))
                bkmk-linkding--bookmarks))
   (bkmk-linkding--tag-folder-scope
    (seq-filter (lambda (bookmark)
                  (bkmk-linkding--path-prefix-p
                   bkmk-linkding--tag-folder-scope
                   (bkmk-linkding--folder-path bookmark)))
                bkmk-linkding--bookmarks))
   (t bkmk-linkding--bookmarks)))

(defun bkmk-linkding--all-tags ()
  "Return ordinary tags in the selected folder scope."
  (sort (delete-dups
         (apply #'append (mapcar #'bkmk-linkding--user-tags
                                 (bkmk-linkding--bookmarks-in-scope))))
        #'string-lessp))

(defun bkmk-linkding--replace-folder-prefix (path old new)
  "Replace OLD prefix in folder PATH with NEW."
  (when (equal old (seq-take path (length old)))
    (append new (seq-drop path (length old)))))

(defun bkmk-linkding--path-prefix-p (prefix path)
  "Return non-nil when PREFIX is an ancestor of or equal to PATH."
  (and path (equal prefix (seq-take path (length prefix)))))

(defun bkmk-linkding--visible-bookmarks ()
  "Return bookmarks matching the active sidebar filter."
  (pcase bkmk-linkding--filter
    ('folder (seq-filter (lambda (bookmark)
                           (bkmk-linkding--path-prefix-p
                            bkmk-linkding--filter-value
                            (bkmk-linkding--folder-path bookmark)))
                         bkmk-linkding--bookmarks))
    ('tag (seq-filter (lambda (bookmark)
                        (member bkmk-linkding--filter-value
                                (bkmk-linkding--user-tags bookmark)))
                      (bkmk-linkding--bookmarks-in-scope)))
    ('unfiled (seq-filter (lambda (bookmark)
                            (null (bkmk-linkding--folder-path bookmark)))
                          bkmk-linkding--bookmarks))
    (_ bkmk-linkding--bookmarks)))

(defun bkmk-linkding--bookmark-at-point ()
  "Return the bookmark represented by the current list row."
  (let ((id (tabulated-list-get-id)))
    (or (seq-find (lambda (bookmark)
                    (equal id (bkmk-linkding-bookmark-id bookmark)))
                  bkmk-linkding--bookmarks)
        (user-error "No bookmark at point"))))

(defun bkmk-linkding--list-entries ()
  "Build `tabulated-list-entries' for the active filter."
  (mapcar
   (lambda (bookmark)
     (list (bkmk-linkding-bookmark-id bookmark)
           (vector
            (or (bkmk-linkding-bookmark-title bookmark) "")
            (bkmk-linkding-bookmark-url bookmark)
            (string-join (bkmk-linkding--user-tags bookmark) ", "))))
   (bkmk-linkding--visible-bookmarks)))

(defun bkmk-linkding--redraw-list ()
  "Redraw the bookmark list while preserving its selected ID."
  (when-let ((buffer (get-buffer bkmk-linkding--list-buffer)))
    (with-current-buffer buffer
      (setq tabulated-list-entries (bkmk-linkding--list-entries))
      (tabulated-list-print t))))

(defun bkmk-linkding--insert-sidebar-row (label kind &optional value face)
  "Insert sidebar LABEL carrying filter KIND and VALUE using FACE."
  (let ((start (point)))
    (insert label "\n")
    (add-text-properties start (1- (point))
                         `(bkmk-kind ,kind bkmk-value ,value
                                     mouse-face highlight
                                     help-echo "mouse-1: select"
                                     keymap ,bkmk-linkding--sidebar-row-map
                                     face ,face))))

(defun bkmk-linkding--folder-has-children-p (path folders)
  "Return non-nil when PATH has a direct child in FOLDERS."
  (seq-some (lambda (candidate)
              (and (= (length candidate) (1+ (length path)))
                   (equal path (butlast candidate))))
            folders))

(defun bkmk-linkding--folder-visible-p (path)
  "Return non-nil when PATH is visible in the collapsed tree."
  (or (= (length path) 1)
      (member (butlast path) bkmk-linkding--expanded-folders)))

(defun bkmk-linkding--redraw-sidebar ()
  "Rebuild the folder and tag sidebar."
  (when-let ((buffer (get-buffer bkmk-linkding--sidebar-buffer)))
    (with-current-buffer buffer
      (let ((inhibit-read-only t))
        (erase-buffer)
        (insert (propertize "BOOKMARKS\n" 'face 'bold))
        (bkmk-linkding--insert-sidebar-row "  All" 'all)
        (bkmk-linkding--insert-sidebar-row "  Unfiled" 'unfiled)
        (insert (propertize "\nFOLDERS\n" 'face 'bold))
        (let ((folders (bkmk-linkding--all-folders)))
          (dolist (path folders)
            (when (bkmk-linkding--folder-visible-p path)
              (let* ((children (bkmk-linkding--folder-has-children-p path folders))
                     (expanded (member path bkmk-linkding--expanded-folders))
                     (marker (cond ((not children) "  ") (expanded "▾ ") (t "▸ "))))
                (bkmk-linkding--insert-sidebar-row
                 (format "%s%s%s"
                         (make-string (* 2 (1- (length path))) ?\s)
                         marker (car (last path)))
                 'folder path 'bkmk-linkding-folder-face)))))
        (insert (propertize
                 (if bkmk-linkding--tag-folder-scope "\nTAGS IN SELECTION\n" "\nTAGS\n")
                 'face 'bold))
        (dolist (tag (bkmk-linkding--all-tags))
          (bkmk-linkding--insert-sidebar-row
           (concat "  #" tag) 'tag tag 'bkmk-linkding-tag-face))
        (goto-char (point-min))
        (forward-line 1)))))

(defun bkmk-linkding-sidebar-choose ()
  "Toggle or apply the folder or tag filter at point."
  (interactive)
  (let ((kind (get-text-property (point) 'bkmk-kind))
        (value (get-text-property (point) 'bkmk-value)))
    (unless kind (user-error "No filter at point"))
    (pcase kind
      ('folder
       (if (member value bkmk-linkding--expanded-folders)
           (setq bkmk-linkding--expanded-folders
                 (delete value bkmk-linkding--expanded-folders))
         (push value bkmk-linkding--expanded-folders))
       (setq bkmk-linkding--tag-folder-scope value))
      ('unfiled (setq bkmk-linkding--tag-folder-scope 'unfiled))
      ('all (setq bkmk-linkding--tag-folder-scope nil)))
    (setq bkmk-linkding--filter kind
          bkmk-linkding--filter-value value)
    (bkmk-linkding--redraw-sidebar)
    (bkmk-linkding--redraw-list)
    (when-let ((window (get-buffer-window bkmk-linkding--list-buffer)))
      (select-window window))))

(defun bkmk-linkding-sidebar-click (event)
  "Select the sidebar item clicked by mouse EVENT."
  (interactive "e")
  (mouse-set-point event)
  (bkmk-linkding-sidebar-choose))

(defun bkmk-linkding--sidebar-target ()
  "Return the sidebar target at point as a (KIND . VALUE) pair."
  (let ((kind (get-text-property (point) 'bkmk-kind)))
    (unless (memq kind '(folder tag))
      (user-error "Select a folder or tag first"))
    (cons kind (get-text-property (point) 'bkmk-value))))

(defun bkmk-linkding--patch-tags-without-refresh (bookmark tags)
  "Replace BOOKMARK tags with TAGS without redrawing."
  (bkmk-linkding--request
   "PATCH"
   (bkmk-linkding--api-url
    (format "bookmarks/%s/" (bkmk-linkding-bookmark-id bookmark)))
   `((tag_names . ,(vconcat tags)))))

(defun bkmk-linkding-sidebar-new-folder ()
  "Explain how to create a Linkding pseudo-folder."
  (interactive)
  (message "Linkding cannot store empty folders; press m on a bookmark and enter parent/child"))

(defun bkmk-linkding-sidebar-rename ()
  "Rename the selected pseudo-folder or tag collection-wide."
  (interactive)
  (pcase-let* ((`(,kind . ,value) (bkmk-linkding--sidebar-target))
               (old-name (if (eq kind 'folder) (car (last value)) value))
               (new-name (read-string (format "Rename %s to: " old-name))))
    (when (string-empty-p (string-trim new-name))
      (user-error "Name cannot be empty"))
    (if (eq kind 'folder)
        (let* ((parent (butlast value))
               (replacement (append parent (list (bkmk-linkding--slug-segment new-name)))))
          (dolist (bookmark bkmk-linkding--bookmarks)
            (when-let ((new-path (bkmk-linkding--replace-folder-prefix
                                  (bkmk-linkding--folder-path bookmark)
                                  value replacement)))
              (bkmk-linkding--patch-tags-without-refresh
               bookmark
               (bkmk-linkding--tags-with-folder
                new-path (bkmk-linkding--user-tags bookmark))))))
      (dolist (bookmark bkmk-linkding--bookmarks)
        (when (member value (bkmk-linkding--user-tags bookmark))
          (bkmk-linkding--patch-tags-without-refresh
           bookmark
           (mapcar (lambda (tag) (if (equal tag value) new-name tag))
                   (bkmk-linkding-bookmark-tags bookmark))))))
    (bkmk-linkding-refresh)))

(defun bkmk-linkding-sidebar-delete ()
  "Delete the selected pseudo-folder or tag collection-wide."
  (interactive)
  (pcase-let ((`(,kind . ,value) (bkmk-linkding--sidebar-target)))
    (when (yes-or-no-p (format "Remove %s %s everywhere? " kind
                               (if (listp value) (string-join value "/") value)))
      (dolist (bookmark bkmk-linkding--bookmarks)
        (let ((path (bkmk-linkding--folder-path bookmark))
              (user-tags (bkmk-linkding--user-tags bookmark)))
          (pcase kind
            ('folder
             (when (and path (equal value (seq-take path (length value))))
               (bkmk-linkding--patch-tags-without-refresh bookmark user-tags)))
            ('tag
             (when (member value user-tags)
               (bkmk-linkding--patch-tags-without-refresh
                bookmark
                (bkmk-linkding--tags-with-folder
                 path (delete value (copy-sequence user-tags)))))))))
      (setq bkmk-linkding--filter 'all
            bkmk-linkding--filter-value nil)
      (bkmk-linkding-refresh))))

(defun bkmk-linkding--absolute-preview-url (url)
  "Resolve preview URL against the configured Linkding server."
  (if (string-match-p "\\`https?://" url)
      url
    (concat (bkmk-linkding--origin) "/" (string-remove-prefix "/" url))))

(defun bkmk-linkding--preview-image (url)
  "Fetch same-origin image URL and return an Emacs image object."
  (setq url (bkmk-linkding--absolute-preview-url url))
  (when (bkmk-linkding--same-origin-p url)
    (let ((url-request-extra-headers
           `(("Authorization" . ,(concat "Token " (bkmk-linkding--token))))))
      (when-let ((buffer (url-retrieve-synchronously url t t 15)))
        (with-current-buffer buffer
          (unwind-protect
              (progn
                (goto-char (point-min))
                (when (and (re-search-forward "\r?\n\r?\n" nil t)
                           (< (- (point-max) (point)) (* 8 1024 1024)))
                  (create-image (buffer-substring-no-properties (point) (point-max))
                                nil t :max-width 500 :max-height 400)))
            (kill-buffer buffer)))))))

(defun bkmk-linkding-show ()
  "Show the selected bookmark in the preview pane."
  (interactive)
  (let ((bookmark (bkmk-linkding--bookmark-at-point)))
    (with-current-buffer (get-buffer-create bkmk-linkding--preview-buffer)
      (let ((inhibit-read-only t))
        (setq bkmk-linkding--preview-bookmark bookmark)
        (erase-buffer)
        (insert (propertize (bkmk-linkding-bookmark-title bookmark)
                            'face '(:height 1.3 :weight bold))
                "\n\n"
                (propertize (bkmk-linkding-bookmark-url bookmark)
                            'face 'link)
                "\n\n")
        (when-let ((folder (bkmk-linkding--folder-path bookmark)))
          (insert (propertize "Folder: " 'face 'bold)
                  (string-join folder "/") "\n"))
        (when-let ((tags (bkmk-linkding--user-tags bookmark)))
          (insert (propertize "Tags: " 'face 'bold)
                  (string-join tags ", ") "\n"))
        (unless (string-empty-p (bkmk-linkding-bookmark-description bookmark))
          (insert "\n" (bkmk-linkding-bookmark-description bookmark) "\n"))
        (when (and bkmk-linkding-preview-images
                   (display-graphic-p)
                   (bkmk-linkding-bookmark-preview-url bookmark))
          (when-let ((image (bkmk-linkding--preview-image
                             (bkmk-linkding-bookmark-preview-url bookmark))))
            (insert "\n" image "\n")))
        (goto-char (point-min))))
    (when-let ((window (get-buffer-window bkmk-linkding--preview-buffer)))
      (select-window window))))

(defun bkmk-linkding-open ()
  "Open the selected bookmark in the default browser."
  (interactive)
  (browse-url (bkmk-linkding-bookmark-url (bkmk-linkding--bookmark-at-point))))

(defun bkmk-linkding-preview-open ()
  "Open the bookmark displayed in the preview pane."
  (interactive)
  (unless bkmk-linkding--preview-bookmark
    (user-error "No bookmark is being previewed"))
  (browse-url (bkmk-linkding-bookmark-url bkmk-linkding--preview-bookmark)))

(defun bkmk-linkding-copy-url ()
  "Copy the selected bookmark URL."
  (interactive)
  (let ((url (bkmk-linkding-bookmark-url (bkmk-linkding--bookmark-at-point))))
    (kill-new url)
    (message "Copied %s" url)))

(defun bkmk-linkding--tags-with-folder (folder user-tags)
  "Build a Linkding tag list from FOLDER and USER-TAGS."
  (let ((folder-tag (and folder (bkmk-linkding--encode-folder folder))))
    (delete-dups (append user-tags (and folder-tag (list folder-tag))))))

(defun bkmk-linkding--patch (bookmark fields)
  "Patch BOOKMARK with JSON alist FIELDS and refresh."
  (bkmk-linkding--request
   "PATCH"
   (bkmk-linkding--api-url
    (format "bookmarks/%s/" (bkmk-linkding-bookmark-id bookmark)))
   fields)
  (bkmk-linkding-refresh))

(defun bkmk-linkding-add (url title description folder tags)
  "Add URL with TITLE, DESCRIPTION, FOLDER, and TAGS."
  (interactive
   (list (read-string "URL: " (or (thing-at-point 'url) ""))
         (read-string "Title (blank lets Linkding scrape): ")
         (read-string "Description: ")
         (read-string "Folder (a/b, blank for unfiled): ")
         (read-string "Tags (comma-separated): ")))
  (let* ((path (and (stringp folder) (not (string-empty-p folder))
                    (split-string folder "[/／]" t "[[:space:]]+")))
         (user-tags (if (stringp tags) (split-string tags "," t "[[:space:]]+") tags))
         (all-tags (append user-tags
                           (when-let ((encoded (bkmk-linkding--encode-folder path)))
                             (list encoded)))))
    (bkmk-linkding--request
     "POST" (bkmk-linkding--api-url "bookmarks/")
     `((url . ,url) (title . ,title) (description . ,description)
       (tag_names . ,(vconcat all-tags))))
    (bkmk-linkding-refresh)))

(defun bkmk-linkding-edit ()
  "Edit the selected bookmark's title and description."
  (interactive)
  (let ((bookmark (bkmk-linkding--bookmark-at-point)))
    (bkmk-linkding--patch
     bookmark
     `((title . ,(read-string "Title: " (bkmk-linkding-bookmark-title bookmark)))
       (description . ,(read-string
                        "Description: "
                        (bkmk-linkding-bookmark-description bookmark)))))))

(defun bkmk-linkding-edit-tags ()
  "Replace ordinary tags on the selected bookmark."
  (interactive)
  (let* ((bookmark (bkmk-linkding--bookmark-at-point))
         (input (read-string "Tags (comma-separated): "
                             (string-join (bkmk-linkding--user-tags bookmark) ", ")))
         (tags (split-string input "," t "[[:space:]]+")))
    (bkmk-linkding--patch
     bookmark
     `((tag_names . ,(vconcat
                      (bkmk-linkding--tags-with-folder
                       (bkmk-linkding--folder-path bookmark) tags)))))))

(defun bkmk-linkding-move ()
  "Move the selected bookmark to a pseudo-folder."
  (interactive)
  (let* ((bookmark (bkmk-linkding--bookmark-at-point))
         (current (bkmk-linkding--folder-path bookmark))
         (input (read-string "Folder (a/b, blank for unfiled): "
                             (and current (string-join current "/"))))
         (path (unless (string-empty-p input)
                 (split-string input "[/／]" t "[[:space:]]+"))))
    (bkmk-linkding--patch
     bookmark
     `((tag_names . ,(vconcat
                      (bkmk-linkding--tags-with-folder
                       path (bkmk-linkding--user-tags bookmark))))))))

(defun bkmk-linkding-delete ()
  "Delete the selected bookmark, retaining one-level undo data."
  (interactive)
  (let ((bookmark (bkmk-linkding--bookmark-at-point)))
    (when (yes-or-no-p (format "Delete %s? " (bkmk-linkding-bookmark-title bookmark)))
      (bkmk-linkding--request
       "DELETE"
       (bkmk-linkding--api-url
        (format "bookmarks/%s/" (bkmk-linkding-bookmark-id bookmark))))
      (setq bkmk-linkding--last-deleted bookmark)
      (bkmk-linkding-refresh))))

(defun bkmk-linkding-undo-delete ()
  "Recreate the last bookmark deleted in this Emacs session."
  (interactive)
  (unless bkmk-linkding--last-deleted
    (user-error "Nothing to restore"))
  (let ((bookmark bkmk-linkding--last-deleted))
    (bkmk-linkding--request
     "POST" (bkmk-linkding--api-url "bookmarks/")
     `((url . ,(bkmk-linkding-bookmark-url bookmark))
       (title . ,(bkmk-linkding-bookmark-title bookmark))
       (description . ,(bkmk-linkding-bookmark-description bookmark))
       (tag_names . ,(vconcat (bkmk-linkding-bookmark-tags bookmark)))))
    (setq bkmk-linkding--last-deleted nil)
    (bkmk-linkding-refresh)))

(defun bkmk-linkding-search (query)
  "Replace the list with server-side search results for QUERY."
  (interactive "sSearch Linkding: ")
  (setq bkmk-linkding--bookmarks (bkmk-linkding--fetch-all query)
        bkmk-linkding--filter 'all
        bkmk-linkding--filter-value nil)
  (bkmk-linkding--redraw-sidebar)
  (bkmk-linkding--redraw-list)
  (message "%d matching bookmarks; refresh to clear" (length bkmk-linkding--bookmarks)))

(defun bkmk-linkding-refresh ()
  "Reload all bookmarks from Linkding and redraw the UI."
  (interactive)
  (setq bkmk-linkding--bookmarks (bkmk-linkding--fetch-all))
  (bkmk-linkding--redraw-sidebar)
  (bkmk-linkding--redraw-list)
  (message "Loaded %d Linkding bookmarks" (length bkmk-linkding--bookmarks)))

(defvar-keymap bkmk-linkding-list-mode-map
  :parent tabulated-list-mode-map
  "RET" #'bkmk-linkding-show
  "j" #'next-line
  "k" #'previous-line
  "l" #'bkmk-linkding-show
  "h" #'windmove-left
  "TAB" #'other-window
  "o" #'bkmk-linkding-open
  "y" #'bkmk-linkding-copy-url
  "a" #'bkmk-linkding-add
  "e" #'bkmk-linkding-edit-tags
  "E" #'bkmk-linkding-edit
  "m" #'bkmk-linkding-move
  "d" #'bkmk-linkding-delete
  "u" #'bkmk-linkding-undo-delete
  "/" #'bkmk-linkding-search
  "r" #'bkmk-linkding-refresh
  "g" #'beginning-of-buffer
  "G" #'end-of-buffer
  "q" #'bkmk-linkding-quit
  "?" #'describe-mode)

(define-derived-mode bkmk-linkding-list-mode tabulated-list-mode "bkmk"
  "Major mode for a Linkding bookmark list."
  (setq tabulated-list-format
        [("Title" 36 t) ("URL" 52 t) ("Tags" 24 t)]
        tabulated-list-padding 1
        tabulated-list-sort-key '("Title" . nil))
  (add-hook 'tabulated-list-revert-hook #'bkmk-linkding-refresh nil t)
  (tabulated-list-init-header))

(defvar-keymap bkmk-linkding-sidebar-mode-map
  :parent special-mode-map
  "RET" #'bkmk-linkding-sidebar-choose
  "l" #'bkmk-linkding-sidebar-choose
  "j" #'next-line
  "k" #'previous-line
  "g" #'beginning-of-buffer
  "G" #'end-of-buffer
  "TAB" #'other-window
  "n" #'bkmk-linkding-sidebar-new-folder
  "R" #'bkmk-linkding-sidebar-rename
  "d" #'bkmk-linkding-sidebar-delete
  "r" #'bkmk-linkding-refresh
  "q" #'bkmk-linkding-quit
  "?" #'describe-mode)

(define-derived-mode bkmk-linkding-sidebar-mode special-mode "bkmk-folders"
  "Major mode for Linkding pseudo-folders and tags.")

(defvar-keymap bkmk-linkding-preview-mode-map
  :parent special-mode-map
  "h" #'windmove-left
  "TAB" #'other-window
  "o" #'bkmk-linkding-preview-open
  "q" #'quit-window
  "?" #'describe-mode)

(define-derived-mode bkmk-linkding-preview-mode special-mode "bkmk-preview"
  "Major mode for a Linkding bookmark preview.")

(defun bkmk-linkding--install-evil-bindings ()
  "Make the package keymaps override Evil's normal-state motions."
  (when (fboundp 'evil-make-overriding-map)
    (dolist (map (list bkmk-linkding-sidebar-mode-map
                       bkmk-linkding-list-mode-map
                       bkmk-linkding-preview-mode-map))
      (funcall #'evil-make-overriding-map map 'normal))
    (when (fboundp 'evil-normalize-keymaps)
      (funcall #'evil-normalize-keymaps))))

(with-eval-after-load 'evil
  (bkmk-linkding--install-evil-bindings))

(defun bkmk-linkding--make-layout ()
  "Create and return the sidebar, list, and preview windows."
  (delete-other-windows)
  (let* ((sidebar (selected-window))
         (list-window (split-window sidebar 28 'right))
         (preview (split-window list-window nil 'right)))
    (set-window-buffer sidebar (get-buffer-create bkmk-linkding--sidebar-buffer))
    (set-window-buffer list-window (get-buffer-create bkmk-linkding--list-buffer))
    (set-window-buffer preview (get-buffer-create bkmk-linkding--preview-buffer))
    (list sidebar list-window preview)))

;;;###autoload
(defun bkmk-linkding ()
  "Open the Linkding collection in an Elfeed-style three-pane layout."
  (interactive)
  (setq bkmk-linkding--layout (current-window-configuration)
        bkmk-linkding--expanded-folders nil
        bkmk-linkding--tag-folder-scope nil
        bkmk-linkding--filter 'all
        bkmk-linkding--filter-value nil)
  (with-current-buffer (get-buffer-create bkmk-linkding--sidebar-buffer)
    (bkmk-linkding-sidebar-mode))
  (with-current-buffer (get-buffer-create bkmk-linkding--list-buffer)
    (bkmk-linkding-list-mode))
  (with-current-buffer (get-buffer-create bkmk-linkding--preview-buffer)
    (bkmk-linkding-preview-mode))
  (bkmk-linkding--make-layout)
  (bkmk-linkding-refresh)
  (select-window (get-buffer-window bkmk-linkding--list-buffer)))

(defun bkmk-linkding-quit ()
  "Close bkmk buffers and restore the previous window layout."
  (interactive)
  (dolist (name (list bkmk-linkding--sidebar-buffer
                      bkmk-linkding--list-buffer
                      bkmk-linkding--preview-buffer))
    (when-let ((buffer (get-buffer name))) (kill-buffer buffer)))
  (when (window-configuration-p bkmk-linkding--layout)
    (set-window-configuration bkmk-linkding--layout)))

(provide 'bkmk-linkding)
;;; bkmk-linkding.el ends here
